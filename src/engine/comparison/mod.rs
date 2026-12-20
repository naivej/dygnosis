//! Structural compare of two parsed models. No numeric steady state, no solver.

pub(crate) mod compare_navigation;
pub mod compare_snapshots;
mod near_equations;
pub mod semantic_diff;

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::engine::analysis::equations::EquationRow;
use crate::engine::analysis::model_info::{
    AssignedNumbers, Calibration, assigned_numbers, heterogeneous_dimension_names,
};
use crate::engine::analysis::timing::TimingAnalysis;
use crate::engine::comparison::semantic_diff::equations::EquationSide;
use crate::engine::comparison::semantic_diff::{
    ComparisonBudgets, ComparisonCoverage, ComparisonVersions, SemanticDiff, SourceChanges,
};
use crate::engine::language::intern::Name;
use crate::engine::language::lexer::{TokenKind, tokenize};
use crate::engine::language::model::{
    Assignment, Decl, EndvalInstruction, Model, PathBlock, PathTarget, PeriodPoint, PeriodRange,
    ShockBlock, ShockBlockKind, ShockKind, ShockOperation, ShockOptions, ShockStmt,
    WrittenDeclaration,
};
use crate::engine::language::parser::normalized_source;
use crate::engine::language::span::{LineIndex, Span};
pub(crate) use semantic_diff::equations::ComparisonModel;

const VALUE_TOL: f64 = 1e-12;
const EQ_CHANGE_RATIO: f64 = 0.4;

/// A parameter present in both models whose calibration differs.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ParameterChange {
    pub name: String,
    pub old_value: Option<f64>,
    pub new_value: Option<f64>,
    pub old_raw: String,
    pub new_raw: String,
}

/// One side of a shared symbol. Null metadata means the file did not write it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SymbolSide {
    pub kind: String,
    pub long_name: Option<String>,
    pub tex_name: Option<String>,
}

/// A shared name whose kind or explicit metadata differs. Sorted by `name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SymbolChange {
    pub name: String,
    pub before: SymbolSide,
    pub after: SymbolSide,
}

/// Near-match pairing of one removed and one added equation.
/// Names and tags are side-specific; there is no single `index`, `name`, or `tags`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EquationChange {
    pub index_old: usize,
    pub index_new: usize,
    pub text_old: String,
    pub text_new: String,
    /// `aggregate` or `heterogeneous`.
    pub domain: String,
    /// Null for an aggregate equation. The dimension name for a heterogeneous equation.
    pub dimension: Option<String>,
    pub name_old: Option<String>,
    pub name_new: Option<String>,
    pub tags_old: BTreeMap<String, String>,
    pub tags_new: BTreeMap<String, String>,
}

/// One counted equation in an add/remove list. `index` is the equation-object identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct IndexedEquation {
    pub index: usize,
    pub text: String,
    /// `aggregate` or `heterogeneous`.
    pub domain: String,
    /// Null for an aggregate equation. The dimension name for a heterogeneous equation.
    pub dimension: Option<String>,
    /// Null when the equation has no nonempty `name` tag.
    pub name: Option<String>,
    /// Full written tag map, including empty-string flags and the `name` key.
    pub tags: BTreeMap<String, String>,
}

/// Leftover rows that share a nonempty name present on both sides and were not paired as a change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnmatchedSameName {
    pub name: String,
    /// Null for an aggregate group. The dimension name for a heterogeneous group.
    /// Always serialized, including JSON null.
    pub dimension: Option<String>,
    pub removed: Vec<IndexedEquation>,
    pub added: Vec<IndexedEquation>,
}

/// One heterogeneity dimension, paired with the same rules as aggregate equations.
/// `heterogeneous_equations` lists these sorted by `dimension`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HeterogeneousEquationDiff {
    pub dimension: String,
    pub added: Vec<IndexedEquation>,
    pub removed: Vec<IndexedEquation>,
    pub changed: Vec<EquationChange>,
    pub unmatched_same_name: Vec<UnmatchedSameName>,
}

impl HeterogeneousEquationDiff {
    fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.changed.is_empty()
            && self.unmatched_same_name.is_empty()
    }
}

/// A verified location in the source file the caller supplied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceLocation {
    pub line: u32,
    pub column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WrittenPeriod {
    pub kind: String,
    pub text: String,
}

/// One side of a written shock instruction. Absent fields do not apply to that form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShockSetting {
    /// Provenance retained through pairing; never part of the public setting.
    #[serde(skip)]
    pub(crate) source_span: Option<Span>,
    #[serde(skip)]
    pub(crate) occurrence_id: usize,
    /// Exact accepted assignment token range for shared semantic ownership.
    /// Instruction-list position and written span cannot replace this proof.
    #[serde(skip)]
    pub(crate) assignment_tokens: Option<std::ops::Range<usize>>,
    pub block: String,
    /// Heterogeneity dimension for a `shocks(heterogeneity=…)` row. Absent on ordinary shocks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heterogeneity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub written_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_explicit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_location: Option<SourceLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_setup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub references: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub measure: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub periods: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub learnt_in: Option<WrittenPeriod>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relative_to_initval: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_exogenous: Option<String>,
    pub overwrite: bool,
    #[serde(skip_serializing_if = "is_written_context_status")]
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_uri: Option<String>,
}

/// An added, removed, or clearly paired change to one written shock instruction.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShockSetupChange {
    pub form: String,
    pub role: String,
    pub target: String,
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<ShockSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<ShockSetting>,
}

/// The original text and optional file identity used to verify compare locations.
#[derive(Clone, Copy, Debug)]
pub struct CompareSource<'a> {
    pub text: &'a str,
    pub origin_uri: Option<&'a str>,
}

/// Structural diff. JSON has no computed steady-state keys.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ModelDiff {
    #[serde(skip)]
    pub(crate) input_counts: (ComparisonCounts, ComparisonCounts),
    pub added_endogenous: Vec<String>,
    pub removed_endogenous: Vec<String>,
    pub common_endogenous: Vec<String>,
    pub added_exogenous: Vec<String>,
    pub removed_exogenous: Vec<String>,
    pub common_exogenous: Vec<String>,
    pub added_parameters: Vec<String>,
    pub removed_parameters: Vec<String>,
    pub common_parameters: Vec<String>,
    pub changed_parameter_values: Vec<ParameterChange>,
    /// Shared names whose kind or explicit `long_name` / TeX differs. Empty when none do.
    pub symbols_changed: Vec<SymbolChange>,
    pub added_equations: Vec<IndexedEquation>,
    pub removed_equations: Vec<IndexedEquation>,
    pub changed_equations: Vec<EquationChange>,
    /// Aggregate leftovers only. Empty when every shared name was paired or absent.
    pub unmatched_same_name: Vec<UnmatchedSameName>,
    /// One entry per heterogeneity dimension that has a model block on either side, sorted by name.
    /// A dimension with no counted-equation diff still appears; its four lists are empty.
    pub heterogeneous_equations: Vec<HeterogeneousEquationDiff>,
    pub shock_setup_changes: Vec<ShockSetupChange>,
    pub comparison_versions: ComparisonVersions,
    pub semantic: SemanticDiff,
    pub source_changes: SourceChanges,
    pub coverage: ComparisonCoverage,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ComparisonDimensionCounts {
    dimension: String,
    n_endogenous: usize,
    n_equations: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct ComparisonCounts {
    n_endogenous: usize,
    n_equations: usize,
    heterogeneity_dimensions: Vec<ComparisonDimensionCounts>,
}

impl ModelDiff {
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(obj) = v.as_object_mut() {
            obj.insert("markdown".to_string(), Value::String(self.to_markdown()));
        }
        v
    }

    pub fn to_markdown(&self) -> String {
        let mut lines = vec!["# Model diff".to_string()];

        fn section(lines: &mut Vec<String>, title: &str, items: &[String]) {
            if items.is_empty() {
                return;
            }
            lines.push(String::new());
            lines.push(format!("## {title}"));
            for item in items {
                lines.push(format!("- {item}"));
            }
        }

        section(&mut lines, "Added endogenous", &self.added_endogenous);
        section(&mut lines, "Removed endogenous", &self.removed_endogenous);
        section(&mut lines, "Added exogenous", &self.added_exogenous);
        section(&mut lines, "Removed exogenous", &self.removed_exogenous);
        section(&mut lines, "Added parameters", &self.added_parameters);
        section(&mut lines, "Removed parameters", &self.removed_parameters);

        if !self.changed_parameter_values.is_empty() {
            lines.push(String::new());
            lines.push("## Changed parameter values".into());
            for p in &self.changed_parameter_values {
                if let (Some(old), Some(new)) = (p.old_value, p.new_value) {
                    lines.push(format!("- `{}`: {} -> {}", p.name, old, new));
                } else {
                    lines.push(format!(
                        "- `{}`: `{}` -> `{}`",
                        p.name, p.old_raw, p.new_raw
                    ));
                }
            }
        }

        if !self.symbols_changed.is_empty() {
            lines.push(String::new());
            lines.push("## Changed symbols".into());
            for symbol in &self.symbols_changed {
                lines.push(format!("- {}", format_symbol_change(symbol)));
            }
        }

        let setup_changes: Vec<&ShockSetupChange> = self
            .shock_setup_changes
            .iter()
            .filter(|change| !is_shock_analysis_change(change))
            .collect();
        if !setup_changes.is_empty() {
            lines.push(String::new());
            lines.push("## Shock setup changes".into());
            for change in setup_changes {
                lines.push(format!("- {}", format_shock_change(change)));
            }
        }
        let analysis_changes: Vec<&ShockSetupChange> = self
            .shock_setup_changes
            .iter()
            .filter(|change| is_shock_analysis_change(change))
            .collect();
        if !analysis_changes.is_empty() {
            lines.push(String::new());
            lines.push("## Shock analysis setup".into());
            for change in analysis_changes {
                lines.push(format!("- {}", format_shock_change(change)));
            }
        }

        push_equation_sections(
            &mut lines,
            "##",
            &self.changed_equations,
            &self.unmatched_same_name,
            &self.added_equations,
            &self.removed_equations,
        );
        for block in &self.heterogeneous_equations {
            if block.is_empty() {
                continue;
            }
            lines.push(String::new());
            lines.push(format!(
                "## Heterogeneous equations (`{}`)",
                markdown_escape(&block.dimension)
            ));
            push_equation_sections(
                &mut lines,
                "###",
                &block.changed,
                &block.unmatched_same_name,
                &block.added,
                &block.removed,
            );
        }

        if lines.len() == 1 {
            lines.push(String::new());
            lines.push("_No structural or calibration changes detected._".into());
        }
        lines.push(String::new());
        lines.join("\n")
    }
}

/// Compare `model_a` (before) with `model_b` (after).
pub fn compare_models(model_a: &Model, model_b: &Model) -> ModelDiff {
    compare_models_with_sources(model_a, model_b, None, None)
}

/// Compare two parsed models, attaching row locations only when each source text
/// is exactly the text parsed for that model. The original compare entry point
/// remains safe for models built from spliced includes.
pub fn compare_models_with_sources(
    model_a: &Model,
    model_b: &Model,
    source_a: Option<CompareSource<'_>>,
    source_b: Option<CompareSource<'_>>,
) -> ModelDiff {
    compare_models_with_budgets(
        model_a,
        model_b,
        source_a,
        source_b,
        ComparisonBudgets::default(),
    )
}

/// Shared comparison with explicit optional-detail limits. Legacy arrays keep
/// their existing meanings even when a detail limit is reached.
pub fn compare_models_with_budgets(
    model_a: &Model,
    model_b: &Model,
    source_a: Option<CompareSource<'_>>,
    source_b: Option<CompareSource<'_>>,
    budgets: ComparisonBudgets,
) -> ModelDiff {
    compare_retained_models(
        ComparisonModel::new(model_a, None),
        ComparisonModel::new(model_b, None),
        source_a,
        source_b,
        budgets,
        true,
    )
}

pub(crate) fn compare_captured_models(
    model_a: ComparisonModel<'_>,
    model_b: ComparisonModel<'_>,
    source_a: Option<CompareSource<'_>>,
    source_b: Option<CompareSource<'_>>,
) -> ModelDiff {
    compare_retained_models(
        model_a,
        model_b,
        source_a,
        source_b,
        ComparisonBudgets::default(),
        false,
    )
}

fn compare_retained_models(
    model_a: ComparisonModel<'_>,
    model_b: ComparisonModel<'_>,
    source_a: Option<CompareSource<'_>>,
    source_b: Option<CompareSource<'_>>,
    budgets: ComparisonBudgets,
    compare_model_macro_records: bool,
) -> ModelDiff {
    let (before, after) = (model_a.side(), model_b.side());
    let (model_a, model_b) = (model_a.model, model_b.model);
    let (old, counts_a) = SymbolTable::collect(model_a);
    let (new, counts_b) = SymbolTable::collect(model_b);
    let symbols = [old, new];
    let SymbolChanges {
        endogenous,
        exogenous,
        parameters,
        changed,
        changed_parameter_values,
    } = symbol_changes(&symbols);

    let mut input_counts = (counts_a, counts_b);
    input_counts.0.n_equations = before.count;
    input_counts.1.n_equations = after.count;
    let (added_eq, removed_eq, changed_eq, unmatched_same_name, heterogeneous_equations) =
        if before.same_aggregate_structure(&after) {
            Default::default()
        } else {
            let (old, old_dimensions) = pairing_rows(&before, model_a);
            let (new, new_dimensions) = pairing_rows(&after, model_b);
            let (added, removed, changes, unmatched) =
                diff_equations(&old, &new, AGGREGATE_DOMAIN, None);
            let dimensions =
                diff_heterogeneous_equations(old_dimensions, new_dimensions, &mut input_counts);
            (added, removed, changes, unmatched, dimensions)
        };
    let mut diff = ModelDiff {
        input_counts,
        added_endogenous: endogenous.added,
        removed_endogenous: endogenous.removed,
        common_endogenous: endogenous.common,
        added_exogenous: exogenous.added,
        removed_exogenous: exogenous.removed,
        common_exogenous: exogenous.common,
        added_parameters: parameters.added,
        removed_parameters: parameters.removed,
        common_parameters: parameters.common,
        changed_parameter_values,
        symbols_changed: changed,
        added_equations: added_eq,
        removed_equations: removed_eq,
        changed_equations: changed_eq,
        unmatched_same_name,
        heterogeneous_equations,
        shock_setup_changes: diff_shock_setup(model_a, model_b, source_a, source_b),
        comparison_versions: ComparisonVersions::default(),
        semantic: SemanticDiff::new(budgets),
        source_changes: SourceChanges::default(),
        coverage: ComparisonCoverage::default(),
    };
    crate::engine::comparison::semantic_diff::populate(
        &before,
        &after,
        &symbols,
        &mut diff,
        compare_model_macro_records,
    );
    crate::engine::comparison::semantic_diff::enforce_output_budget(&mut diff);
    diff
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LearningKey {
    Integer(i32),
    Date(DateKey),
}

/// Dynare's `dates` class compares frequency and period count. Keep an opaque
/// fallback for any spelling we cannot evaluate safely.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DateKey {
    Period { frequency: u8, index: i64 },
    Written(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ShockBucket {
    Stochastic,
    /// Covariance matrix `M_.heterogeneity(d).Sigma_e` for one dimension name.
    Heterogeneous(String),
    Skew(String),
    Deterministic,
    Surprise,
    Heteroskedastic,
    Learnt(LearningKey),
    Path(LearningKey),
    Other,
}

struct ShockInstruction {
    form: &'static str,
    role: &'static str,
    target: String,
    setting: ShockSetting,
    bucket: ShockBucket,
    span: Span,
}

impl ShockInstruction {
    fn same_written_setting(&self, other: &Self) -> bool {
        self.form == other.form
            && self.role == other.role
            && self.target == other.target
            && self.setting.block == other.setting.block
            && self.setting.heterogeneity == other.setting.heterogeneity
            && self.setting.group == other.setting.group
            && self.setting.group_explicit == other.setting.group_explicit
            && self.setting.measure == other.setting.measure
            && self.setting.operation == other.setting.operation
            && self.setting.periods == other.setting.periods
            && self.setting.values == other.setting.values
            && self.setting.learnt_in == other.setting.learnt_in
            && self.setting.relative_to_initval == other.setting.relative_to_initval
            && self.setting.released_exogenous == other.setting.released_exogenous
            && self.setting.overwrite == other.setting.overwrite
            && self.setting.status == other.setting.status
    }

    fn pairing_key(&self) -> (&str, &str, &str, Option<&str>, Option<&str>) {
        (
            self.form,
            self.role,
            &self.target,
            self.setting.group.as_deref(),
            self.setting.heterogeneity.as_deref(),
        )
    }
}

struct VerifiedSource<'a> {
    text: &'a str,
    index: std::sync::Arc<LineIndex>,
    origin_uri: Option<String>,
}

impl<'a> VerifiedSource<'a> {
    fn new(model: &'a Model, supplied: Option<CompareSource<'_>>) -> Option<Self> {
        let supplied = supplied?;
        if normalized_source(supplied.text) != model.source {
            return None;
        }
        Some(Self {
            text: &model.source,
            index: model.line_index(),
            origin_uri: supplied.origin_uri.map(str::to_string),
        })
    }

    fn location(&self, span: Span) -> Option<SourceLocation> {
        self.text.get(span.start as usize..span.end as usize)?;
        let start = self.index.position(self.text, span.start);
        let end = self.index.position(self.text, span.end);
        Some(SourceLocation {
            line: start.line + 1,
            column: start.character + 1,
            end_line: end.line + 1,
            end_column: end.character + 1,
        })
    }
}

#[derive(Default)]
struct BaselineUse {
    setups: BTreeSet<&'static str>,
    targets: BTreeSet<String>,
}

#[derive(Default)]
struct ContextRelevance {
    baselines: BTreeMap<(String, &'static str), BaselineUse>,
    timed: bool,
    timing_targets: BTreeSet<String>,
    paths: bool,
    heteroskedastic: bool,
    heteroskedastic_targets: BTreeSet<String>,
}

impl ContextRelevance {
    fn for_pair(before: &Model, after: &Model) -> Self {
        let mut relevance = Self::default();
        relevance.add_model(before);
        relevance.add_model(after);
        relevance
    }

    fn add_model(&mut self, model: &Model) {
        let regular_endval_names: HashSet<_> = model
            .endval_instructions
            .iter()
            .filter(|block| is_default_learning(block.learnt_in.as_ref()))
            .flat_map(|block| {
                block
                    .entries
                    .iter()
                    .map(|row| model.name(row.name).to_string())
            })
            .collect();
        for block in &model.shock_blocks {
            if !block.scheduled.is_empty() {
                self.timed = true;
            }
            for row in &block.scheduled {
                let target = model.name(row.name).to_string();
                self.timing_targets.insert(target.clone());
                if block.kind == ShockBlockKind::Multiplicative {
                    let baseline = if block.options.relative_to_initval
                        || !regular_endval_names.contains(&target)
                    {
                        "initval"
                    } else {
                        "endval"
                    };
                    let use_record = self
                        .baselines
                        .entry((target.clone(), baseline))
                        .or_default();
                    use_record.setups.insert("mshocks");
                    use_record.targets.insert(target);
                } else if block.kind == ShockBlockKind::Heteroskedastic {
                    self.heteroskedastic = true;
                    self.heteroskedastic_targets.insert(target);
                }
            }
            if block.kind == ShockBlockKind::Heteroskedastic {
                self.heteroskedastic = true;
            }
        }
        self.paths |= model.shock_paths.iter().any(|block| block.completed);
        for block in model.shock_paths.iter().filter(|block| block.completed) {
            for stanza in &block.stanzas {
                self.timed = true;
                let path_name = path_target(model, &stanza.target).1;
                self.timing_targets.insert(path_name.clone());
                for value in &stanza.values {
                    for reference in &value.path_refs {
                        if matches!(reference.namespace.as_deref(), Some("initval" | "init")) {
                            let name = model.name(reference.name).to_string();
                            let use_record = self.baselines.entry((name, "initval")).or_default();
                            use_record.setups.insert("shock_paths");
                            use_record.targets.insert(path_name.clone());
                        }
                    }
                }
            }
        }
        for block in &model.controlled_paths {
            for stanza in &block.stanzas {
                self.timed = true;
                self.timing_targets
                    .insert(path_target(model, &stanza.target).1);
            }
        }
        for block in &model.endval_instructions {
            for row in &block.entries {
                self.timed = true;
                self.timing_targets.insert(model.name(row.name).to_string());
            }
        }
    }
}

fn diff_shock_setup(
    before: &Model,
    after: &Model,
    source_before: Option<CompareSource<'_>>,
    source_after: Option<CompareSource<'_>>,
) -> Vec<ShockSetupChange> {
    let before_source = VerifiedSource::new(before, source_before);
    let after_source = VerifiedSource::new(after, source_after);
    let relevance = ContextRelevance::for_pair(before, after);
    let old = shock_instructions(before, before_source.as_ref(), &relevance);
    let new = shock_instructions(after, after_source.as_ref(), &relevance);
    let mut used_old = vec![false; old.len()];
    let mut used_new = vec![false; new.len()];

    // Cancel unchanged duplicates one at a time. Source positions are never
    // part of identity; moving a block without changing it is not a shock diff.
    for (i, item) in old.iter().enumerate() {
        if let Some(j) = new
            .iter()
            .enumerate()
            .find(|(j, candidate)| !used_new[*j] && item.same_written_setting(candidate))
            .map(|(j, _)| j)
        {
            used_old[i] = true;
            used_new[j] = true;
        }
    }

    let mut pending: Vec<(u8, u32, usize, ShockSetupChange)> = Vec::new();
    for (i, item) in old.iter().enumerate() {
        if used_old[i] {
            continue;
        }
        let matches_old = old
            .iter()
            .enumerate()
            .filter(|(k, candidate)| !used_old[*k] && candidate.pairing_key() == item.pairing_key())
            .count();
        let matches_new: Vec<usize> = new
            .iter()
            .enumerate()
            .filter(|(k, candidate)| !used_new[*k] && candidate.pairing_key() == item.pairing_key())
            .map(|(k, _)| k)
            .collect();
        if matches_old == 1 && matches_new.len() == 1 {
            let j = matches_new[0];
            used_old[i] = true;
            used_new[j] = true;
            pending.push((
                0,
                new[j].span.start,
                j,
                ShockSetupChange {
                    form: item.form.to_string(),
                    role: item.role.to_string(),
                    target: item.target.clone(),
                    change: "changed".into(),
                    before: Some(item.setting.clone()),
                    after: Some(new[j].setting.clone()),
                },
            ));
        }
    }

    for (i, item) in old.iter().enumerate() {
        if !used_old[i] {
            pending.push((
                1,
                item.span.start,
                i,
                ShockSetupChange {
                    form: item.form.to_string(),
                    role: item.role.to_string(),
                    target: item.target.clone(),
                    change: "removed".into(),
                    before: Some(item.setting.clone()),
                    after: None,
                },
            ));
        }
    }
    for (j, item) in new.iter().enumerate() {
        if !used_new[j] {
            pending.push((
                0,
                item.span.start,
                j,
                ShockSetupChange {
                    form: item.form.to_string(),
                    role: item.role.to_string(),
                    target: item.target.clone(),
                    change: "added".into(),
                    before: None,
                    after: Some(item.setting.clone()),
                },
            ));
        }
    }
    pending.sort_by_key(|(side, offset, index, _)| (*side, *offset, *index));
    pending
        .into_iter()
        .map(|(_, _, _, change)| change)
        .collect()
}

fn source_text(model: &Model, span: Span) -> Option<&str> {
    model.source.get(span.start as usize..span.end as usize)
}

fn written_period(model: &Model, point: &PeriodPoint, span: Option<Span>) -> WrittenPeriod {
    let (kind, fallback) = match point {
        PeriodPoint::Integer(value) => ("integer", value.to_string()),
        PeriodPoint::Date(date) => ("date", date.text.clone()),
        PeriodPoint::End => ("end", "end".into()),
    };
    let text = span
        .and_then(|span| source_text(model, span))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .unwrap_or(fallback);
    WrittenPeriod {
        kind: kind.into(),
        text,
    }
}

fn learning_key(point: Option<&PeriodPoint>) -> LearningKey {
    match point {
        Some(PeriodPoint::Integer(value)) => LearningKey::Integer(*value),
        Some(PeriodPoint::Date(date)) => LearningKey::Date(date_replacement_key(&date.text)),
        _ => LearningKey::Integer(1),
    }
}

/// The 7.2 grammar admits DATE followed by zero or more `+ INT_NUMBER`s.
/// Match the installed `dates` class's frequency and period count without
/// changing the written value shown in compare output.
fn date_replacement_key(text: &str) -> DateKey {
    let compact: String = text.chars().filter(|ch| !ch.is_whitespace()).collect();
    let fallback = DateKey::Written(compact.to_ascii_lowercase());
    (|| {
        let mut terms = compact.split('+');
        let base = terms.next()?;
        let unit_at = base.bytes().position(|byte| byte.is_ascii_alphabetic())?;
        let year = base[..unit_at].parse::<i64>().ok()?;
        let suffix = base[unit_at..].to_ascii_lowercase();
        let (frequency, subperiod): (u8, i64) = match suffix.as_str() {
            "y" | "a" => (1, 0),
            "s1" | "h1" => (2, 1),
            "s2" | "h2" => (2, 2),
            "q1" => (4, 1),
            "q2" => (4, 2),
            "q3" => (4, 3),
            "q4" => (4, 4),
            _ => {
                let month = suffix.strip_prefix('m')?.parse::<u8>().ok()?;
                if !(1..=12).contains(&month) || suffix != format!("m{month}") {
                    return None;
                }
                (12, i64::from(month))
            }
        };
        let mut index = year
            .checked_mul(i64::from(frequency))?
            .checked_add(subperiod)?;
        for term in terms {
            if term.is_empty() || !term.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            index = index.checked_add(term.parse::<i64>().ok()?)?;
        }
        Some(DateKey::Period { frequency, index })
    })()
    .unwrap_or(fallback)
}

fn is_default_learning(point: Option<&PeriodPoint>) -> bool {
    matches!(learning_key(point), LearningKey::Integer(1))
}

fn period_ranges(model: &Model, ranges: &[PeriodRange]) -> Vec<String> {
    ranges
        .iter()
        .map(|range| {
            source_text(model, range.span)
                .map(str::trim)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let first = written_period(model, &range.first, None).text;
                    match &range.last {
                        Some(last) => format!("{first}:{}", written_period(model, last, None).text),
                        None => first,
                    }
                })
        })
        .collect()
}

fn base_shock_setting(
    block: &str,
    options: Option<&ShockOptions>,
    learnt_in: Option<(&PeriodPoint, Option<Span>)>,
    model: &Model,
    span: Span,
    source: Option<&VerifiedSource<'_>>,
) -> ShockSetting {
    let learnt_in =
        learnt_in.map(|(point, written_span)| written_period(model, point, written_span));
    ShockSetting {
        source_span: Some(span),
        occurrence_id: 0,
        assignment_tokens: None,
        block: block.into(),
        heterogeneity: None,
        domain: None,
        written_target: None,
        group: None,
        group_explicit: None,
        group_location: None,
        related_setup: None,
        related_target: None,
        references: None,
        measure: None,
        operation: None,
        periods: None,
        values: None,
        learnt_in,
        relative_to_initval: None,
        released_exogenous: None,
        overwrite: options.is_some_and(|options| options.overwrite),
        status: "active".into(),
        location: source.and_then(|source| source.location(span)),
        origin_uri: source.and_then(|source| source.origin_uri.clone()),
    }
}

fn operation_name(operation: ShockOperation) -> &'static str {
    match operation {
        ShockOperation::Values => "values",
        ShockOperation::Add => "add",
        ShockOperation::Multiply => "multiply",
        ShockOperation::Scales => "scales",
    }
}

enum ShockBlockRef<'a> {
    Shocks(&'a ShockBlock),
    Path(&'a PathBlock),
    Controlled(&'a PathBlock),
    Endval(&'a EndvalInstruction),
}

fn shock_instructions(
    model: &Model,
    source: Option<&VerifiedSource<'_>>,
    relevance: &ContextRelevance,
) -> Vec<ShockInstruction> {
    let mut blocks = Vec::new();
    for block in &model.shock_blocks {
        blocks.push((block.span.start, ShockBlockRef::Shocks(block)));
    }
    for block in model.shock_paths.iter().filter(|block| block.completed) {
        blocks.push((block.span.start, ShockBlockRef::Path(block)));
    }
    for block in &model.controlled_paths {
        blocks.push((block.span.start, ShockBlockRef::Controlled(block)));
    }
    for block in &model.endval_instructions {
        blocks.push((block.span.start, ShockBlockRef::Endval(block)));
    }
    blocks.sort_by_key(|(start, _)| *start);

    let mut out = Vec::new();
    for (_, block) in blocks {
        match block {
            ShockBlockRef::Shocks(block) => append_shock_block(&mut out, model, block, source),
            ShockBlockRef::Path(block) => append_path_block(&mut out, model, block, source),
            ShockBlockRef::Controlled(block) => {
                append_controlled_block(&mut out, model, block, source)
            }
            ShockBlockRef::Endval(block) => append_endval_block(&mut out, model, block, source),
        }
    }
    append_context_instructions(&mut out, model, source, relevance);
    append_analysis_instructions(&mut out, model, source);
    out.sort_by_key(|item| item.span.start);
    for (index, item) in out.iter_mut().enumerate() {
        item.setting.occurrence_id = index;
    }
    out
}

fn mark_superseded(out: &mut [ShockInstruction], mut applies: impl FnMut(&ShockBucket) -> bool) {
    for item in out {
        if applies(&item.bucket) {
            item.setting.status = "superseded".into();
        }
    }
}

/// `HeterogeneousShocksStatement::writeOutput` zeros `M_.heterogeneity(d).Sigma_e`
/// only when `overwrite` is set, then writes this block. Other dimensions and
/// ordinary `M_.Sigma_e` are left alone. An empty overwrite block is that
/// dimension's reset.
fn append_heterogeneous_shock_block(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    block: &ShockBlock,
    source: Option<&VerifiedSource<'_>>,
) {
    let Some(dimension) = block
        .options
        .heterogeneity
        .as_ref()
        .map(|(name, _)| model.name(*name).to_string())
    else {
        return;
    };
    let bucket = ShockBucket::Heterogeneous(dimension.clone());
    if block.options.overwrite {
        mark_superseded(out, |existing| {
            existing == &ShockBucket::Heterogeneous(dimension.clone())
        });
    }

    let mut written = Vec::new();
    for stmt in &block.stochastic {
        if matches!(stmt.kind, ShockKind::Skew(_)) {
            continue;
        }
        let mut item = stochastic_instruction(model, stmt, &block.options, source);
        item.setting.heterogeneity = Some(dimension.clone());
        item.bucket = bucket.clone();
        written.push(item);
    }
    written.sort_by_key(|item| item.span.start);
    if written.is_empty() && block.options.overwrite {
        let mut setting = base_shock_setting(
            "shocks",
            Some(&block.options),
            None,
            model,
            block.span,
            source,
        );
        setting.heterogeneity = Some(dimension);
        out.push(ShockInstruction {
            form: "shock_reset",
            role: "reset",
            target: "heterogeneous variance/covariance settings".into(),
            setting,
            bucket,
            span: block.span,
        });
    }
    out.extend(written);
}

fn block_learning(options: &ShockOptions) -> Option<(&PeriodPoint, Option<Span>)> {
    options
        .learnt_in
        .as_ref()
        .map(|point| (point, options.learnt_in_span))
}

fn append_shock_block(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    block: &ShockBlock,
    source: Option<&VerifiedSource<'_>>,
) {
    let opts = &block.options;
    if block.kind == ShockBlockKind::Heterogeneous {
        append_heterogeneous_shock_block(out, model, block, source);
        return;
    }
    let block_name = match block.kind {
        ShockBlockKind::Multiplicative => "mshocks",
        ShockBlockKind::Surprise => "shocks(surprise)",
        ShockBlockKind::Heteroskedastic => "heteroskedastic_shocks",
        _ => "shocks",
    };
    let learnt = opts.learnt_in.as_ref();
    let learnt_key = learning_key(learnt);
    let default_learning = is_default_learning(learnt);
    let bucket = match block.kind {
        ShockBlockKind::Surprise => ShockBucket::Surprise,
        ShockBlockKind::Heteroskedastic => ShockBucket::Heteroskedastic,
        ShockBlockKind::Multiplicative | ShockBlockKind::LearntIn if !default_learning => {
            ShockBucket::Learnt(learnt_key.clone())
        }
        _ => ShockBucket::Deterministic,
    };

    if opts.overwrite {
        match &bucket {
            ShockBucket::Surprise => {
                mark_superseded(out, |existing| *existing == ShockBucket::Surprise)
            }
            ShockBucket::Heteroskedastic => {
                mark_superseded(out, |existing| *existing == ShockBucket::Heteroskedastic)
            }
            ShockBucket::Learnt(key) => mark_superseded(out, |existing| {
                existing == &ShockBucket::Learnt(key.clone())
            }),
            _ if block.kind == ShockBlockKind::Multiplicative => {
                mark_superseded(out, |existing| *existing == ShockBucket::Deterministic)
            }
            _ => mark_superseded(out, |existing| {
                matches!(
                    existing,
                    ShockBucket::Deterministic | ShockBucket::Stochastic
                )
            }),
        }
    }

    let mut written = Vec::new();
    if block.kind == ShockBlockKind::Regular {
        for stmt in &block.stochastic {
            written.push(stochastic_instruction(model, stmt, opts, source));
        }
    }
    for row in &block.scheduled {
        let form = match block.kind {
            ShockBlockKind::Surprise => "surprise_shock",
            ShockBlockKind::Heteroskedastic => "heteroskedastic_shock",
            _ => "scheduled_shock",
        };
        let mut setting = base_shock_setting(
            block_name,
            Some(opts),
            block_learning(opts),
            model,
            row.span,
            source,
        );
        setting.operation = Some(operation_name(row.operation).into());
        setting.periods = Some(period_ranges(model, &row.periods));
        setting.values = Some(row.values.iter().map(|value| value.text.clone()).collect());
        if block.kind == ShockBlockKind::Multiplicative {
            setting.relative_to_initval = Some(opts.relative_to_initval);
        }
        written.push(ShockInstruction {
            form,
            role: "scheduled",
            target: model.name(row.name).into(),
            setting,
            bucket: bucket.clone(),
            span: row.span,
        });
    }
    written.sort_by_key(|item| item.span.start);
    if written.is_empty() && opts.overwrite {
        let target = match &bucket {
            ShockBucket::Surprise => "surprise shocks",
            ShockBucket::Heteroskedastic => "heteroskedastic shocks",
            ShockBucket::Learnt(_) => "learnt shocks",
            _ if block.kind == ShockBlockKind::Multiplicative => "deterministic shocks",
            _ => "deterministic schedules and variance/covariance settings",
        };
        out.push(ShockInstruction {
            form: "shock_reset",
            role: "reset",
            target: target.into(),
            setting: base_shock_setting(
                block_name,
                Some(opts),
                block_learning(opts),
                model,
                block.span,
                source,
            ),
            bucket: ShockBucket::Other,
            span: block.span,
        });
    }
    for item in written {
        if let ShockBucket::Skew(triple) = &item.bucket {
            mark_superseded(out, |existing| {
                existing == &ShockBucket::Skew(triple.clone())
            });
        }
        out.push(item);
    }
}

fn stochastic_instruction(
    model: &Model,
    stmt: &ShockStmt,
    opts: &ShockOptions,
    source: Option<&VerifiedSource<'_>>,
) -> ShockInstruction {
    let (role, measure, names): (&str, &str, Vec<_>) = match &stmt.kind {
        ShockKind::Var(name) => ("size", "variance", vec![*name]),
        ShockKind::Stderr(name) => ("size", "stderr", vec![*name]),
        ShockKind::Cov(names) => ("pair", "covariance", names.clone()),
        ShockKind::Corr { a, b } => ("pair", "correlation", vec![*a, *b]),
        ShockKind::Skew(names) if names.len() == 1 => ("skew", "skewness", names.clone()),
        ShockKind::Skew(names) => ("skew", "co_skewness", names.clone()),
    };
    let mut source_names: Vec<String> = names.iter().map(|name| model.name(*name).into()).collect();
    let written_target = source_names.join(",");
    source_names.sort();
    let mut setting = base_shock_setting("shocks", Some(opts), None, model, stmt.span, source);
    setting.measure = Some(measure.into());
    setting.values = stochastic_rhs_text(model, stmt).map(|value| vec![value]);
    setting.domain = Some(
        if names
            .iter()
            .all(|name| model.varobs.iter().any(|observed| observed.name == *name))
        {
            "measurement_error"
        } else {
            "exogenous"
        }
        .into(),
    );
    if names.len() > 1 || role == "skew" {
        setting.written_target = Some(written_target);
    }
    let target = source_names.join(",");
    // The 7.2 driver stores `skew e` as the tensor triple (e,e,e).
    let canonical_target = if role == "skew" && names.len() == 1 {
        format!("{target},{target},{target}")
    } else {
        target.clone()
    };
    ShockInstruction {
        form: "stochastic_shock",
        role,
        target: canonical_target.clone(),
        setting,
        bucket: if role == "skew" {
            ShockBucket::Skew(canonical_target)
        } else {
            ShockBucket::Stochastic
        },
        span: stmt.span,
    }
}

fn stochastic_rhs_text(model: &Model, stmt: &ShockStmt) -> Option<String> {
    let raw = source_text(model, stmt.span)?;
    let expr_start = stmt
        .rhs_expr
        .map(|expr| {
            model
                .exprs
                .get(expr)
                .span
                .start
                .saturating_sub(stmt.span.start) as usize
        })
        .unwrap_or(raw.len());
    let tokens = tokenize(raw);
    let delimiter = tokens.iter().rev().find(|token| {
        token.span.end as usize <= expr_start
            && match stmt.kind {
                ShockKind::Stderr(_) => {
                    token.kind == TokenKind::Ident && token.text(raw).eq_ignore_ascii_case("stderr")
                }
                _ => token.kind == TokenKind::Eq,
            }
    })?;
    let value_start = delimiter.span.end as usize;
    let value_end = tokens
        .iter()
        .rev()
        .find(|token| token.kind == TokenKind::Semi)
        .map(|token| token.span.start as usize)
        .unwrap_or(raw.len());
    let value = raw.get(value_start..value_end)?.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn append_path_block(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    block: &PathBlock,
    source: Option<&VerifiedSource<'_>>,
) {
    let key = learning_key(block.options.learnt_in.as_ref());
    let bucket = ShockBucket::Path(key.clone());
    if block.options.overwrite {
        mark_superseded(out, |existing| existing == &ShockBucket::Path(key.clone()));
    }
    if block.stanzas.is_empty() && block.options.overwrite {
        out.push(ShockInstruction {
            form: "shock_reset",
            role: "reset",
            target: "shock paths".into(),
            setting: base_shock_setting(
                "shock_paths",
                Some(&block.options),
                block_learning(&block.options),
                model,
                block.span,
                source,
            ),
            bucket: ShockBucket::Other,
            span: block.span,
        });
    }
    for row in &block.stanzas {
        let (role, target, released) = path_target(model, &row.target);
        let mut setting = base_shock_setting(
            "shock_paths",
            Some(&block.options),
            block_learning(&block.options),
            model,
            row.span,
            source,
        );
        setting.operation = Some("values".into());
        setting.periods = Some(period_ranges(model, &row.periods));
        setting.values = Some(row.values.iter().map(|value| value.text.clone()).collect());
        setting.released_exogenous = released;
        out.push(ShockInstruction {
            form: "shock_path",
            role,
            target,
            setting,
            bucket: bucket.clone(),
            span: row.span,
        });
    }
}

fn path_target(model: &Model, target: &PathTarget) -> (&'static str, String, Option<String>) {
    match target {
        PathTarget::Exogenous { name, .. } => ("exogenous", model.name(*name).into(), None),
        PathTarget::Controlled {
            exogenize,
            endogenize,
            ..
        } => (
            "controlled",
            model.name(*exogenize).into(),
            Some(model.name(*endogenize).into()),
        ),
    }
}

fn append_controlled_block(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    block: &PathBlock,
    source: Option<&VerifiedSource<'_>>,
) {
    for row in &block.stanzas {
        let (role, target, released) = path_target(model, &row.target);
        let mut setting = base_shock_setting(
            "perfect_foresight_controlled_paths",
            Some(&block.options),
            block_learning(&block.options),
            model,
            row.span,
            source,
        );
        setting.operation = Some("values".into());
        setting.periods = Some(period_ranges(model, &row.periods));
        setting.values = Some(row.values.iter().map(|value| value.text.clone()).collect());
        setting.released_exogenous = released;
        out.push(ShockInstruction {
            form: "controlled_path",
            role,
            target,
            setting,
            bucket: ShockBucket::Other,
            span: row.span,
        });
    }
}

fn append_endval_block(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    block: &EndvalInstruction,
    source: Option<&VerifiedSource<'_>>,
) {
    for row in &block.entries {
        let mut setting = base_shock_setting(
            "endval",
            None,
            block
                .learnt_in
                .as_ref()
                .map(|point| (point, block.learnt_in_span)),
            model,
            row.span,
            source,
        );
        setting.operation = Some(operation_name(row.operation).into());
        setting.values = Some(vec![row.value.text.clone()]);
        out.push(ShockInstruction {
            form: "endval",
            role: "terminal",
            target: model.name(row.name).into(),
            setting,
            bucket: ShockBucket::Other,
            span: row.span,
        });
    }
}

struct ContextSpec<'a> {
    role: &'static str,
    target: String,
    block: &'a str,
    related_setup: &'a str,
    related_target: Option<String>,
    measure: Option<&'a str>,
    values: Option<Vec<String>>,
    span: Span,
}

fn context_instruction(
    model: &Model,
    source: Option<&VerifiedSource<'_>>,
    spec: ContextSpec<'_>,
) -> ShockInstruction {
    let mut setting = base_shock_setting(spec.block, None, None, model, spec.span, source);
    setting.related_setup = Some(spec.related_setup.into());
    setting.related_target = spec.related_target;
    setting.measure = spec.measure.map(str::to_string);
    setting.values = spec.values;
    setting.status = "written".into();
    ShockInstruction {
        form: "shock_context",
        role: spec.role,
        target: spec.target,
        setting,
        bucket: ShockBucket::Other,
        span: spec.span,
    }
}

fn append_context_instructions(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    source: Option<&VerifiedSource<'_>>,
    relevance: &ContextRelevance,
) {
    append_baseline_context(out, model, source, relevance);
    if relevance.timed {
        let related_target = if relevance.timing_targets.len() == 1 {
            relevance.timing_targets.iter().next().cloned()
        } else {
            None
        };
        for statement in &model.set_time {
            out.push(context_instruction(
                model,
                source,
                ContextSpec {
                    role: "time",
                    target: "set_time".into(),
                    block: "set_time",
                    related_setup: "shock timing",
                    related_target: related_target.clone(),
                    measure: None,
                    values: Some(vec![statement.value.text.clone()]),
                    span: statement.value.span,
                },
            ));
        }
        for option in &model.date_options {
            if !matches!(
                option.command.as_str(),
                "perfect_foresight_setup" | "perfect_foresight_with_expectation_errors_setup"
            ) || !matches!(
                option.name.as_str(),
                "first_simulation_period" | "last_simulation_period"
            ) {
                continue;
            }
            out.push(context_instruction(
                model,
                source,
                ContextSpec {
                    role: "time",
                    target: format!("{}.{}", option.command, option.name),
                    block: &option.command,
                    related_setup: "shock timing",
                    related_target: related_target.clone(),
                    measure: Some(&option.name),
                    values: Some(vec![option.value.text.clone()]),
                    span: option.span,
                },
            ));
        }
    }
    if relevance.paths {
        for declaration in &model.databases {
            for (name, span) in &declaration.names {
                let namespace = model.name(*name);
                let mut item = context_instruction(
                    model,
                    source,
                    ContextSpec {
                        role: "database",
                        target: namespace.into(),
                        block: "database",
                        related_setup: "shock_paths",
                        related_target: None,
                        measure: None,
                        values: None,
                        span: *span,
                    },
                );
                let mut references = Vec::new();
                let mut referring_targets = HashSet::new();
                for block in model.shock_paths.iter().filter(|block| block.completed) {
                    for stanza in &block.stanzas {
                        for value in &stanza.values {
                            if value
                                .path_refs
                                .iter()
                                .any(|reference| reference.namespace.as_deref() == Some(namespace))
                            {
                                referring_targets.insert(path_target(model, &stanza.target).1);
                                if !references.contains(&value.text) {
                                    references.push(value.text.clone());
                                }
                            }
                        }
                    }
                }
                item.setting.related_target = only_target(referring_targets);
                if !references.is_empty() {
                    item.setting.references = Some(references);
                }
                out.push(item);
            }
        }
    }
    if relevance.heteroskedastic {
        let heteroskedastic_target = if relevance.heteroskedastic_targets.len() == 1 {
            relevance.heteroskedastic_targets.iter().next().cloned()
        } else {
            None
        };
        for statement in &model.estimation_statements {
            for option in &statement.data_options {
                let target = if option.name.eq_ignore_ascii_case("first_obs") {
                    "estimation.first_obs"
                } else {
                    "estimation.source"
                };
                out.push(context_instruction(
                    model,
                    source,
                    ContextSpec {
                        role: "data_source",
                        target: target.into(),
                        block: "estimation",
                        related_setup: "heteroskedastic_shocks",
                        related_target: heteroskedastic_target.clone(),
                        measure: Some(&option.name),
                        values: Some(vec![written_option_value(model, option)]),
                        span: option_value_span(option),
                    },
                ));
            }
        }
        for statement in &model.data_statements {
            for option in &statement.options {
                if !matches!(
                    option.name.to_ascii_lowercase().as_str(),
                    "file" | "series" | "first_obs"
                ) {
                    continue;
                }
                let target = if option.name.eq_ignore_ascii_case("first_obs") {
                    "data.first_obs"
                } else {
                    "data.source"
                };
                out.push(context_instruction(
                    model,
                    source,
                    ContextSpec {
                        role: "data_source",
                        target: target.into(),
                        block: "data",
                        related_setup: "heteroskedastic_shocks",
                        related_target: heteroskedastic_target.clone(),
                        measure: Some(&option.name),
                        values: Some(vec![written_option_value(model, option)]),
                        span: option_value_span(option),
                    },
                ));
            }
        }
    }
}

fn only_target(targets: HashSet<String>) -> Option<String> {
    if targets.len() == 1 {
        targets.into_iter().next()
    } else {
        None
    }
}

fn option_value_span(option: &crate::engine::language::model::FamilyOption) -> Span {
    Span {
        start: option.span.start,
        end: option.value_span.end,
    }
}

fn written_option_value(
    model: &Model,
    option: &crate::engine::language::model::FamilyOption,
) -> String {
    source_text(model, option.value_span)
        .map(str::trim)
        .map(str::to_string)
        .unwrap_or_else(|| option.value_text.clone())
}

fn written_assignment_value(model: &Model, assignment: &Assignment) -> String {
    source_text(model, assignment.span)
        .and_then(|text| text.split_once('=').map(|(_, value)| value))
        .map(|value| value.trim().trim_end_matches(';').trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| assignment.expression.clone())
}

fn append_baseline_context(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    source: Option<&VerifiedSource<'_>>,
    relevance: &ContextRelevance,
) {
    for ((target, baseline), usage) in &relevance.baselines {
        let related_setup = usage
            .setups
            .iter()
            .copied()
            .collect::<Vec<_>>()
            .join(" and ");
        let related_target = if usage.targets.len() == 1 {
            usage.targets.iter().next().cloned()
        } else {
            None
        };
        if *baseline == "initval" {
            for assignment in &model.initval {
                if model.name(assignment.name) == target {
                    let mut instruction = context_instruction(
                        model,
                        source,
                        ContextSpec {
                            role: "baseline",
                            target: target.clone(),
                            block: "initval",
                            related_setup: &related_setup,
                            related_target: related_target.clone(),
                            measure: None,
                            values: Some(vec![written_assignment_value(model, assignment)]),
                            span: assignment.span,
                        },
                    );
                    instruction.setting.assignment_tokens = (!assignment.active_tokens.is_empty())
                        .then(|| assignment.active_tokens.clone());
                    out.push(instruction);
                }
            }
        } else {
            for block in &model.endval_instructions {
                if !is_default_learning(block.learnt_in.as_ref()) {
                    continue;
                }
                for row in &block.entries {
                    if model.name(row.name) == target {
                        out.push(context_instruction(
                            model,
                            source,
                            ContextSpec {
                                role: "baseline",
                                target: target.clone(),
                                block: "endval",
                                related_setup: &related_setup,
                                related_target: related_target.clone(),
                                measure: Some(operation_name(row.operation)),
                                values: Some(vec![row.value.text.clone()]),
                                span: row.span,
                            },
                        ));
                    }
                }
            }
        }
    }
}

fn append_analysis_instructions(
    out: &mut Vec<ShockInstruction>,
    model: &Model,
    source: Option<&VerifiedSource<'_>>,
) {
    for block in &model.shock_group_blocks {
        for row in &model.shock_groups[block.row_start..block.row_end] {
            let mut setting =
                base_shock_setting("shock_groups", None, None, model, row.span, source);
            setting.group = Some(block.group.clone());
            setting.group_explicit = Some(block.group_span.is_some());
            setting.status = "written".into();
            setting.group_location = block
                .group_span
                .or(Some(block.span))
                .and_then(|span| source.and_then(|source| source.location(span)));
            setting.values = Some(
                row.members
                    .iter()
                    .map(|(name, _)| model.name(*name).to_string())
                    .collect(),
            );
            out.push(ShockInstruction {
                form: "shock_group",
                role: "membership",
                target: row.label.clone(),
                setting,
                bucket: ShockBucket::Other,
                span: row.span,
            });
        }
    }
    for block in &model.init2shocks_blocks {
        for row in &block.rows {
            let mut setting =
                base_shock_setting("init2shocks", None, None, model, row.span, source);
            setting.group = Some(block.group.clone());
            setting.group_explicit = Some(block.group_span.is_some());
            setting.status = "written".into();
            setting.group_location = block
                .group_span
                .or(Some(block.span))
                .and_then(|span| source.and_then(|source| source.location(span)));
            setting.values = Some(vec![model.name(row.exo).into()]);
            out.push(ShockInstruction {
                form: "init2shocks",
                role: "attribution",
                target: model.name(row.endo).into(),
                setting,
                bucket: ShockBucket::Other,
                span: row.span,
            });
        }
    }
}

fn is_shock_analysis_change(change: &ShockSetupChange) -> bool {
    matches!(change.form.as_str(), "shock_group" | "init2shocks")
}

fn is_written_context_status(status: &String) -> bool {
    status == "written"
}

fn format_shock_change(change: &ShockSetupChange) -> String {
    if change.form == "shock_context" {
        return format_context_change(change);
    }
    if is_shock_analysis_change(change) {
        return format_analysis_change(change);
    }
    let setting = change.after.as_ref().or(change.before.as_ref());
    let measurement_error =
        setting.and_then(|setting| setting.domain.as_deref()) == Some("measurement_error");
    let multiplicative = setting.is_some_and(|setting| setting.block == "mshocks");
    let label = match (change.form.as_str(), change.role.as_str()) {
        ("stochastic_shock", _) if measurement_error => "measurement error",
        ("stochastic_shock", _) => "stochastic shock",
        ("scheduled_shock", _) if multiplicative => "multiplicative shock",
        ("scheduled_shock", _) => "temporary shock",
        ("surprise_shock", _) => "surprise shock",
        ("heteroskedastic_shock", _) => "heteroskedastic shock",
        ("shock_path", "controlled") | ("controlled_path", _) => "controlled path",
        ("shock_path", _) => "exogenous path",
        ("endval", _) => "terminal value",
        ("shock_reset", _) => "overwrite reset",
        _ => "shock setup",
    };
    let shown_target = setting
        .and_then(|setting| setting.written_target.as_deref())
        .unwrap_or(&change.target);
    let dimension = setting.and_then(|setting| setting.heterogeneity.as_deref());
    let prefix = match dimension {
        Some(dimension) => format!(
            "{} — {label} (heterogeneity {})",
            markdown_escape(shown_target),
            markdown_escape(dimension)
        ),
        None => format!("{} — {label}", markdown_escape(shown_target)),
    };
    let detail = match (&change.before, &change.after) {
        (None, Some(after)) => format!("added: {}", setting_summary(after)),
        (Some(before), None) => format!("removed: {}", setting_summary(before)),
        (Some(before), Some(after)) => {
            let fields = changed_setting_fields(before, after);
            if fields.is_empty() {
                "changed".into()
            } else {
                fields.join("; ")
            }
        }
        (None, None) => "changed".into(),
    };
    format!("{prefix}: {detail}{}", change_location(change))
}

fn change_location(change: &ShockSetupChange) -> String {
    match (&change.before, &change.after) {
        (Some(before), Some(after)) => match (&before.location, &after.location) {
            (Some(a), Some(b)) => format!(" (before line {}; after line {})", a.line, b.line),
            (Some(a), None) => format!(" (before line {})", a.line),
            (None, Some(b)) => format!(" (after line {})", b.line),
            _ => String::new(),
        },
        (Some(before), None) => before
            .location
            .as_ref()
            .map(|loc| format!(" (before line {})", loc.line))
            .unwrap_or_default(),
        (None, Some(after)) => after
            .location
            .as_ref()
            .map(|loc| format!(" (after line {})", loc.line))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn format_context_change(change: &ShockSetupChange) -> String {
    let setting = change.after.as_ref().or(change.before.as_ref());
    let related = setting.and_then(|setting| setting.related_setup.as_deref());
    let affected = setting
        .and_then(|setting| setting.related_target.as_deref())
        .filter(|target| *target != change.target)
        .map(|target| format!(" for {}", markdown_escape(target)))
        .unwrap_or_default();
    let title = match change.role.as_str() {
        "baseline" => format!(
            "{} — written baseline for {}{}",
            markdown_escape(&change.target),
            markdown_escape(related.unwrap_or("shock setup")),
            affected
        ),
        "time" => format!(
            "Shock timing — {}{}",
            markdown_escape(&change.target),
            affected
        ),
        "database" => format!(
            "Shock path database — {}{}",
            markdown_escape(&change.target),
            affected
        ),
        "data_source" => format!(
            "Heteroskedastic data — {}{}",
            markdown_escape(&change.target),
            affected
        ),
        _ => format!("Shock context — {}", markdown_escape(&change.target)),
    };
    let detail = match (&change.before, &change.after) {
        (None, Some(after)) => format!("added: {}", context_setting_summary(after)),
        (Some(before), None) => format!("removed: {}", context_setting_summary(before)),
        (Some(before), Some(after)) => {
            let fields = changed_setting_fields(before, after);
            if fields.is_empty() {
                "changed".into()
            } else {
                fields.join("; ")
            }
        }
        (None, None) => "changed".into(),
    };
    format!("{title}: {detail}{}", change_location(change))
}

fn context_setting_summary(setting: &ShockSetting) -> String {
    let mut parts = vec![markdown_escape(&setting.block)];
    if let Some(measure) = &setting.measure {
        parts.push(markdown_escape(measure));
    }
    if let Some(values) = &setting.values {
        parts.push(markdown_list(values));
    }
    if let Some(references) = &setting.references {
        parts.push(format!("referenced by {}", markdown_list(references)));
    }
    parts.join(" ")
}

fn format_analysis_change(change: &ShockSetupChange) -> String {
    let setting = change.after.as_ref().or(change.before.as_ref());
    let group = setting
        .and_then(|setting| setting.group.as_deref())
        .unwrap_or("default");
    let label = if change.form == "shock_group" {
        "shock group"
    } else {
        "initial-condition attribution"
    };
    let prefix = format!(
        "{} / {} — {label}",
        markdown_escape(group),
        markdown_escape(&change.target)
    );
    let value_label = if change.form == "shock_group" {
        "members"
    } else {
        "attributed to"
    };
    let detail = match (&change.before, &change.after) {
        (None, Some(after)) => format!(
            "added: {value_label} {}",
            markdown_optional_list(after.values.as_deref())
        ),
        (Some(before), None) => format!(
            "removed: {value_label} {}",
            markdown_optional_list(before.values.as_deref())
        ),
        (Some(before), Some(after)) => {
            let mut fields = Vec::new();
            if before.group_explicit != after.group_explicit {
                fields.push(format!(
                    "block name {} → {}",
                    analysis_group_option(before),
                    analysis_group_option(after)
                ));
            }
            if before.values != after.values {
                fields.push(format!(
                    "{value_label} {} → {}",
                    markdown_optional_list(before.values.as_deref()),
                    markdown_optional_list(after.values.as_deref())
                ));
            }
            fields.join("; ")
        }
        (None, None) => "changed".into(),
    };
    format!("{prefix}: {detail}{}", change_location(change))
}

fn analysis_group_option(setting: &ShockSetting) -> String {
    if setting.group_explicit == Some(true) {
        format!(
            "name={}",
            markdown_escape(setting.group.as_deref().unwrap_or("default"))
        )
    } else {
        "bare default".into()
    }
}

fn setting_summary(setting: &ShockSetting) -> String {
    let mut parts = vec![markdown_escape(&setting.block)];
    if let Some(domain) = &setting.domain
        && domain == "measurement_error"
    {
        parts.push("measurement error".into());
    }
    if let Some(measure) = &setting.measure {
        parts.push(markdown_escape(measure));
    }
    if let Some(operation) = &setting.operation {
        parts.push(markdown_escape(operation));
    }
    if let Some(periods) = &setting.periods {
        parts.push(format!("periods {}", markdown_list(periods)));
    }
    if let Some(values) = &setting.values {
        parts.push(format!("value {}", markdown_list(values)));
    }
    if let Some(learning) = &setting.learnt_in {
        parts.push(format!("learnt in {}", markdown_escape(&learning.text)));
    }
    if let Some(released) = &setting.released_exogenous {
        parts.push(format!("released exogenous {}", markdown_escape(released)));
    }
    if let Some(baseline) = setting.relative_to_initval {
        parts.push(if baseline {
            "baseline option relative_to_initval".into()
        } else {
            "baseline option default".into()
        });
    }
    if setting.overwrite {
        parts.push("overwrite".into());
    }
    if setting.status == "superseded" {
        parts.push(status_label(setting).into());
    }
    parts.join("; ")
}

fn changed_setting_fields(before: &ShockSetting, after: &ShockSetting) -> Vec<String> {
    let mut fields = Vec::new();
    if before.block != after.block {
        fields.push(format!(
            "form {} → {}",
            markdown_escape(&before.block),
            markdown_escape(&after.block)
        ));
    }
    if before.heterogeneity != after.heterogeneity {
        fields.push(format!(
            "heterogeneity {} → {}",
            markdown_optional(before.heterogeneity.as_deref()),
            markdown_optional(after.heterogeneity.as_deref())
        ));
    }
    if before.domain != after.domain {
        fields.push(format!(
            "domain {} → {}",
            markdown_optional(before.domain.as_deref()),
            markdown_optional(after.domain.as_deref())
        ));
    }
    if before.measure != after.measure {
        fields.push(format!(
            "measure {} → {}",
            markdown_optional(before.measure.as_deref()),
            markdown_optional(after.measure.as_deref())
        ));
    }
    if before.operation != after.operation {
        fields.push(format!(
            "operation {} → {}",
            markdown_optional(before.operation.as_deref()),
            markdown_optional(after.operation.as_deref())
        ));
    }
    if before.periods != after.periods {
        fields.push(format!(
            "periods {} → {}",
            markdown_optional_list(before.periods.as_deref()),
            markdown_optional_list(after.periods.as_deref())
        ));
    }
    if before.values != after.values {
        fields.push(format!(
            "value {} → {}",
            markdown_optional_list(before.values.as_deref()),
            markdown_optional_list(after.values.as_deref())
        ));
    }
    if before.learnt_in != after.learnt_in {
        fields.push(format!(
            "learnt in {} → {}",
            markdown_optional(before.learnt_in.as_ref().map(|p| p.text.as_str())),
            markdown_optional(after.learnt_in.as_ref().map(|p| p.text.as_str()))
        ));
    }
    if before.released_exogenous != after.released_exogenous {
        fields.push(format!(
            "released exogenous {} → {}",
            markdown_optional(before.released_exogenous.as_deref()),
            markdown_optional(after.released_exogenous.as_deref())
        ));
    }
    if before.relative_to_initval != after.relative_to_initval {
        fields.push(format!(
            "multiplicative baseline option {} → {}",
            baseline_option(before.relative_to_initval),
            baseline_option(after.relative_to_initval)
        ));
    }
    if before.overwrite != after.overwrite {
        fields.push(format!(
            "overwrite {} → {}",
            before.overwrite, after.overwrite
        ));
    }
    if before.status != after.status {
        fields.push(format!(
            "status {} → {}",
            status_label(before),
            status_label(after)
        ));
    }
    fields
}

fn status_label(setting: &ShockSetting) -> &'static str {
    if setting.status != "superseded" {
        "active"
    } else if matches!(setting.measure.as_deref(), Some("skewness" | "co_skewness")) {
        "superseded by later skew row"
    } else {
        "superseded by overwrite"
    }
}

fn markdown_optional(value: Option<&str>) -> String {
    value.map(markdown_escape).unwrap_or_else(|| "none".into())
}

fn baseline_option(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "relative_to_initval",
        Some(false) => "default",
        None => "not applicable",
    }
}

fn markdown_optional_list(values: Option<&[String]>) -> String {
    values.map(markdown_list).unwrap_or_else(|| "none".into())
}

fn markdown_list(values: &[String]) -> String {
    values
        .iter()
        .map(|value| markdown_escape(value))
        .collect::<Vec<_>>()
        .join(", ")
}

fn markdown_escape(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '\n' | '\r' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '|' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// The structural changes, semantic fields and written token owners must
/// agree on the first final declaration for each name on this side.
struct SymbolTable<'a> {
    model: &'a Model,
    by_name: Vec<(&'a str, &'a Decl)>,
    groups: Vec<Groups>,
    values: AssignedNumbers<'a>,
    timing: std::sync::Arc<TimingAnalysis>,
    written: std::cell::OnceCell<Vec<&'a WrittenDeclaration>>,
}

#[cfg(test)]
thread_local! {
static NAME_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
static SYMBOL_SIDES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
static WRITTEN_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
static SYMBOL_TABLES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}

impl<'a> SymbolTable<'a> {
    fn collect(model: &'a Model) -> (Self, ComparisonCounts) {
        #[cfg(test)]
        SYMBOL_TABLES.update(|n| n + 1);
        // Group selection has its own preference among written declarations.
        // The broad view supplies provenance; it cannot pick every group.
        let timing = TimingAnalysis::for_model(model);
        let declarations = |kinds: &[&str]| {
            if model.has_direct_declarations() {
                model.final_decls(kinds)
            } else {
                timing.symbols.declarations(model, kinds)
            }
        };
        let mut groups = vec![Groups::default(); model.intern.len()];
        let mut aggregate = 0;
        let mut by_dimension = HashMap::new();
        for decl in declarations(&["var"]) {
            groups[decl.name.index()].endogenous = true;
            if let Some(name) = timing.symbols.heterogeneity(decl) {
                *by_dimension.entry(name).or_default() += 1;
            } else {
                aggregate += 1;
            }
        }
        let counts = ComparisonCounts {
            n_endogenous: aggregate,
            n_equations: 0,
            heterogeneity_dimensions: heterogeneous_dimension_names(model)
                .into_iter()
                .map(|name| ComparisonDimensionCounts {
                    dimension: model.name(name).to_owned(),
                    n_endogenous: by_dimension.remove(&name).unwrap_or_default(),
                    n_equations: 0,
                })
                .collect(),
        };
        for decl in declarations(&["varexo", "varexo_det"]) {
            groups[decl.name.index()].exogenous = true;
        }
        let parameters = declarations(&["parameters"]);
        let values = if parameters.is_empty() {
            AssignedNumbers::default()
        } else {
            assigned_numbers(model)
        };
        for decl in parameters {
            groups[decl.name.index()].parameter = true;
        }
        // final_decls returns at most one declaration per interned spelling.
        let mut by_name: Vec<_> = declarations(&["var", "varexo", "varexo_det", "parameters"])
            .into_iter()
            .map(|decl| (model.name(decl.name), decl))
            .collect();
        by_name.sort_unstable_by_key(|&(name, _)| name);
        (
            Self {
                model,
                by_name,
                groups,
                values,
                timing,
                written: std::cell::OnceCell::new(),
            },
            counts,
        )
    }

    fn contains(&self, name: Name) -> bool {
        let groups = self.groups[name.index()];
        groups.endogenous || groups.exogenous || groups.parameter
    }

    fn groups(&self, decl: Option<&Decl>) -> Groups {
        decl.map(|d| self.groups[d.name.index()])
            .unwrap_or_default()
    }

    /// Merge the two sorted sides in the same order for structural lists
    /// and their semantic pointers, without building a third name table.
    fn paired(
        &self,
        other: &Self,
    ) -> impl Iterator<Item = (&'a str, Option<&'a Decl>, Option<&'a Decl>)> {
        let mut old = self.by_name.iter().copied().peekable();
        let mut new = other.by_name.iter().copied().peekable();
        std::iter::from_fn(move || {
            if crate::engine::control::cancelled() {
                return None;
            }
            let name = match (old.peek(), new.peek()) {
                (None, None) => return None,
                (Some(&(name, _)), None) | (None, Some(&(name, _))) => name,
                (Some(&(a, _)), Some(&(b, _))) => a.min(b),
            };
            let left = old.next_if(|&(n, _)| name == n).map(|(_, d)| d);
            let right = new.next_if(|&(n, _)| name == n).map(|(_, d)| d);
            Some((name, left, right))
        })
    }

    /// Both the structural location and the semantic field proof need
    /// the first matching record in execution order. Stable sorting keeps
    /// ties in their original order even for edited public models.
    fn written_at(&self, order: usize, name: Name) -> &[&'a WrittenDeclaration] {
        let key =
            |row: &&WrittenDeclaration| (row.declaration.parse_order, row.declaration.name.index());
        let rows = self.written.get_or_init(|| {
            let mut rows = self
                .model
                .written_declarations
                .iter()
                .take_while(|_| !crate::engine::control::cancelled())
                .collect::<Vec<_>>();
            #[cfg(test)]
            WRITTEN_ROWS.update(|n| n + rows.len());
            rows.sort_by_key(key);
            rows
        });
        let target = (order, name.index());
        let first = rows.partition_point(|row| key(row) < target);
        let rest = &rows[first..];
        &rest[..rest.partition_point(|row| key(row) == target)]
    }

    fn fields(&self, decl: &'a Decl) -> SymbolFields<'a> {
        SymbolFields {
            kind: self
                .timing
                .symbols
                .kind(decl.name)
                .or_else(|| self.model.final_kind_or_written_if_excluded(decl.name))
                .expect("final declaration has a type"),
            dimension: self
                .timing
                .symbols
                .heterogeneity(decl)
                .map(|d| self.model.name(d)),
            long_name: decl.long_name.as_deref(),
            tex_name: decl.tex_name.as_deref(),
        }
    }
}

#[derive(PartialEq)]
struct SymbolFields<'a> {
    kind: &'static str,
    dimension: Option<&'a str>,
    long_name: Option<&'a str>,
    tex_name: Option<&'a str>,
}

impl SymbolFields<'_> {
    fn into_side(self) -> SymbolSide {
        #[cfg(test)]
        SYMBOL_SIDES.update(|n| n + 1);
        SymbolSide {
            kind: match self.dimension {
                Some(name) => format!("{}(heterogeneity={name})", self.kind),
                None => self.kind.to_owned(),
            },
            long_name: self.long_name.map(str::to_owned),
            tex_name: self.tex_name.map(str::to_owned),
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Groups {
    endogenous: bool,
    exogenous: bool,
    parameter: bool,
}

#[derive(Default)]
struct NameChanges {
    added: Vec<String>,
    removed: Vec<String>,
    common: Vec<String>,
}

impl NameChanges {
    fn push(&mut self, name: &str, before: bool, after: bool) {
        let list = match (before, after) {
            (true, true) => &mut self.common,
            (true, false) => &mut self.removed,
            (false, true) => &mut self.added,
            (false, false) => return,
        };
        #[cfg(test)]
        NAME_COPIES.update(|n| n + 1);
        list.push(name.to_owned());
    }
}

#[derive(Default)]
struct SymbolChanges {
    endogenous: NameChanges,
    exogenous: NameChanges,
    parameters: NameChanges,
    changed: Vec<SymbolChange>,
    changed_parameter_values: Vec<ParameterChange>,
}

fn symbol_changes([old, new]: &[SymbolTable<'_>; 2]) -> SymbolChanges {
    let mut changes = SymbolChanges::default();
    for (name, left, right) in old.paired(new) {
        let (a, b) = (old.groups(left), new.groups(right));
        changes.endogenous.push(name, a.endogenous, b.endogenous);
        changes.exogenous.push(name, a.exogenous, b.exogenous);
        changes.parameters.push(name, a.parameter, b.parameter);
        if let (Some(left), Some(right)) = (left, right) {
            if a.parameter
                && b.parameter
                && let Some(change) = changed_parameter(
                    name,
                    old.values.calibration(left.name),
                    new.values.calibration(right.name),
                )
            {
                changes.changed_parameter_values.push(change);
            }
            let before = old.fields(left);
            let after = new.fields(right);
            if before != after {
                changes.changed.push(SymbolChange {
                    name: name.to_owned(),
                    before: before.into_side(),
                    after: after.into_side(),
                });
            }
        }
    }
    changes
}

fn format_symbol_change(change: &SymbolChange) -> String {
    format!(
        "`{}`: {} -> {}",
        markdown_escape(&change.name),
        format_symbol_side(&change.before),
        format_symbol_side(&change.after)
    )
}

fn format_symbol_side(side: &SymbolSide) -> String {
    format!(
        "`{}`, long_name {}, tex {}",
        markdown_escape(&side.kind),
        format_metadata(side.long_name.as_deref()),
        format_metadata(side.tex_name.as_deref())
    )
}

fn format_metadata(value: Option<&str>) -> String {
    match value {
        Some(text) => format!("`{}`", markdown_escape(text)),
        None => "none".to_string(),
    }
}

/// Compare whitespace-normalized expressions without building display
/// strings. Only trailing semicolons after the last word are ignored.
fn same_expression(a: &str, b: &str) -> bool {
    fn words(s: &str) -> std::str::SplitWhitespace<'_> {
        s.trim_end().trim_end_matches(';').split_whitespace()
    }
    a == b || words(a).eq(words(b))
}

pub(crate) fn parameter_value_changed(before: Option<f64>, after: Option<f64>) -> bool {
    match (before, after) {
        (Some(before), Some(after)) => (before - after).abs() > VALUE_TOL,
        (None, None) => false,
        _ => true,
    }
}

fn changed_parameter(
    name: &str,
    before: Calibration<'_>,
    after: Calibration<'_>,
) -> Option<ParameterChange> {
    let old_raw = before
        .assignment
        .map(|a| a.expression.as_str())
        .unwrap_or_default();
    let new_raw = after
        .assignment
        .map(|a| a.expression.as_str())
        .unwrap_or_default();
    (parameter_value_changed(before.value, after.value) || !same_expression(old_raw, new_raw)).then(
        || ParameterChange {
            name: name.to_owned(),
            old_value: before.value,
            new_value: after.value,
            old_raw: old_raw.into(),
            new_raw: new_raw.into(),
        },
    )
}

#[cfg(test)]
thread_local! {static NORMALIZED_EQUATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };}

pub(crate) fn normalize_equation(text: &str) -> String {
    #[cfg(test)]
    NORMALIZED_EQUATIONS.update(|n| n + 1);
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let code = line.split_once("//").map_or(line, |(code, _)| code);
        for word in code.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out.truncate(out.trim_end_matches(';').trim_end().len());
    out
}

const AGGREGATE_DOMAIN: &str = "aggregate";
const HETEROGENEOUS_DOMAIN: &str = "heterogeneous";

/// Normalize once per counted row. The catalog owns identifier, timing and
/// origin data even for the rows that don't need to appear in a diff.
struct PairingRow<'a> {
    row: &'a EquationRow,
    body: &'a str,
}

impl PairingRow<'_> {
    fn key(&self) -> (&str, &BTreeMap<String, String>) {
        (self.body, &self.row.tags)
    }
}

type DimensionRows<'a> = BTreeMap<String, Vec<PairingRow<'a>>>;

fn pairing_rows<'a>(
    side: &'a EquationSide<'_>,
    model: &Model,
) -> (Vec<PairingRow<'a>>, DimensionRows<'a>) {
    let mut aggregate = Vec::new();
    // Empty heterogeneous blocks still have a dimension in the public diff.
    let mut heterogeneous: DimensionRows<'_> = model
        .heterogeneous_models
        .iter()
        .map(|block| (model.name(block.dimension).to_owned(), Vec::new()))
        .collect();
    for (dimension, row, body) in side.rows() {
        if body.is_empty() {
            continue;
        }
        let rows = match dimension {
            Some(name) => heterogeneous.get_mut(name).expect("counted model block"),
            None => &mut aggregate,
        };
        rows.push(PairingRow { row, body });
    }
    (aggregate, heterogeneous)
}

fn diff_heterogeneous_equations(
    old: DimensionRows<'_>,
    new: DimensionRows<'_>,
    counts: &mut (ComparisonCounts, ComparisonCounts),
) -> Vec<HeterogeneousEquationDiff> {
    for (counts, rows) in [(&mut counts.0, &old), (&mut counts.1, &new)] {
        for dimension in &mut counts.heterogeneity_dimensions {
            dimension.n_equations = rows.get(&dimension.dimension).map_or(0, Vec::len);
        }
    }
    let mut names = BTreeSet::new();
    names.extend(old.keys().cloned());
    names.extend(new.keys().cloned());
    names
        .into_iter()
        .map(|dimension| {
            let old_rows = old.get(&dimension).map(Vec::as_slice).unwrap_or(&[]);
            let new_rows = new.get(&dimension).map(Vec::as_slice).unwrap_or(&[]);
            let (added, removed, changed, unmatched_same_name) =
                diff_equations(old_rows, new_rows, HETEROGENEOUS_DOMAIN, Some(&dimension));
            HeterogeneousEquationDiff {
                dimension,
                added,
                removed,
                changed,
                unmatched_same_name,
            }
        })
        .collect()
}

fn equation_name(row: &EquationRow) -> Option<&str> {
    if row.name.is_empty() {
        None
    } else {
        Some(row.name.as_str())
    }
}

/// Dynare's bind/relax tags distinguish regime variants of one name.
/// Other tag fields remain compared values, not occurrence identities.
fn equation_role(row: &EquationRow) -> (Option<&str>, Option<&str>) {
    (
        row.tags.get("bind").map(String::as_str),
        row.tags.get("relax").map(String::as_str),
    )
}

/// Two nonempty names pair only when they are the same name. An unnamed row may pair with either.
fn names_compatible(left: &EquationRow, right: &EquationRow) -> bool {
    match (equation_name(left), equation_name(right)) {
        (Some(old), Some(new)) => old == new,
        _ => true,
    }
}

fn indexed_equation(row: &EquationRow, domain: &str, dimension: Option<&str>) -> IndexedEquation {
    IndexedEquation {
        index: row.index,
        text: row.text.clone(),
        domain: domain.to_string(),
        dimension: dimension.map(str::to_string),
        name: equation_name(row).map(str::to_string),
        tags: row.tags.clone(),
    }
}

fn equation_change(
    old: &EquationRow,
    new: &EquationRow,
    domain: &str,
    dimension: Option<&str>,
) -> EquationChange {
    EquationChange {
        index_old: old.index,
        index_new: new.index,
        text_old: old.text.clone(),
        text_new: new.text.clone(),
        domain: domain.to_string(),
        dimension: dimension.map(str::to_string),
        name_old: equation_name(old).map(str::to_string),
        name_new: equation_name(new).map(str::to_string),
        tags_old: old.tags.clone(),
        tags_new: new.tags.clone(),
    }
}

fn diff_equations(
    old_rows: &[PairingRow<'_>],
    new_rows: &[PairingRow<'_>],
    domain: &str,
    dimension: Option<&str>,
) -> (
    Vec<IndexedEquation>,
    Vec<IndexedEquation>,
    Vec<EquationChange>,
    Vec<UnmatchedSameName>,
) {
    // Index both sides together. Pairing by a name or role must use the
    // original multiplicity, before any duplicate copies are cancelled.
    let mut names: BTreeMap<&str, [Vec<usize>; 2]> = BTreeMap::new();
    for (side, rows) in [old_rows, new_rows].into_iter().enumerate() {
        for (index, item) in rows.iter().enumerate() {
            if let Some(name) = equation_name(item.row) {
                names.entry(name).or_default()[side].push(index);
            }
        }
    }
    let mut used_old = vec![false; old_rows.len()];
    let mut used_new = vec![false; new_rows.len()];
    let mut bypass_old = Vec::new();
    let mut bypass_new = Vec::new();
    let mut changes = Vec::new();
    for [old_idx, new_idx] in names.values() {
        if let ([i], [j]) = (old_idx.as_slice(), new_idx.as_slice()) {
            used_old[*i] = true;
            used_new[*j] = true;
            if old_rows[*i].key() != new_rows[*j].key() {
                changes.push(equation_change(
                    old_rows[*i].row,
                    new_rows[*j].row,
                    domain,
                    dimension,
                ));
            }
        } else if old_idx.len() > 1 || new_idx.len() > 1 {
            let mut roles: BTreeMap<_, [Vec<usize>; 2]> = BTreeMap::new();
            for &i in old_idx {
                roles.entry(equation_role(old_rows[i].row)).or_default()[0].push(i);
            }
            for &j in new_idx {
                roles.entry(equation_role(new_rows[j].row)).or_default()[1].push(j);
            }
            for [old, new] in roles.values() {
                if let ([i], [j]) = (old.as_slice(), new.as_slice()) {
                    used_old[*i] = true;
                    used_new[*j] = true;
                    if old_rows[*i].key() != new_rows[*j].key() {
                        changes.push(equation_change(
                            old_rows[*i].row,
                            new_rows[*j].row,
                            domain,
                            dimension,
                        ));
                    }
                }
            }
            let mut copies: HashMap<_, VecDeque<usize>> = HashMap::new();
            for &j in new_idx {
                if !used_new[j] {
                    copies.entry(new_rows[j].key()).or_default().push_back(j);
                }
            }
            for &i in old_idx {
                if !used_old[i] {
                    if let Some(j) = copies
                        .get_mut(&old_rows[i].key())
                        .and_then(VecDeque::pop_front)
                    {
                        used_new[j] = true;
                    } else {
                        // A changed ambiguous copy cannot become a guessed pair.
                        bypass_old.push(old_rows[i].row);
                    }
                    used_old[i] = true;
                }
            }
            for &j in new_idx {
                if !used_new[j] {
                    bypass_new.push(new_rows[j].row);
                    used_new[j] = true;
                }
            }
        }
    }

    // Remaining named rows have no matching name on the opposite side.
    // An unnamed row can consume any next row of the same body, a named one
    // only the next unnamed row. Both queues preserve the original order.
    let mut by_body: HashMap<&str, [VecDeque<usize>; 2]> = HashMap::new();
    for (j, item) in new_rows.iter().enumerate() {
        if used_new[j] {
            continue;
        }
        let queues = by_body.entry(item.body).or_default();
        queues[0].push_back(j);
        if item.row.name.is_empty() {
            queues[1].push_back(j);
        }
    }
    for (i, item) in old_rows.iter().enumerate() {
        if used_old[i] {
            continue;
        }
        let Some(queues) = by_body.get_mut(item.body) else {
            continue;
        };
        let queue = &mut queues[usize::from(!item.row.name.is_empty())];
        while let Some(j) = queue.pop_front() {
            if used_new[j] {
                continue;
            }
            used_old[i] = true;
            used_new[j] = true;
            if item.row.tags != new_rows[j].row.tags {
                changes.push(equation_change(
                    item.row,
                    new_rows[j].row,
                    domain,
                    dimension,
                ));
            }
            break;
        }
    }
    let left_old = old_rows
        .iter()
        .zip(used_old)
        .filter_map(|(item, used)| (!used).then_some(item))
        .collect();
    let left_new = new_rows
        .iter()
        .zip(used_new)
        .filter_map(|(item, used)| (!used).then_some(item))
        .collect();
    let (near, left_old, left_new) = pair_changed(left_old, left_new, domain, dimension);
    changes.extend(near);
    changes.sort_by_key(|change| (change.index_old, change.index_new));

    let mut removed: Vec<_> = left_old
        .into_iter()
        .chain(bypass_old)
        .map(|row| indexed_equation(row, domain, dimension))
        .collect();
    let mut added: Vec<_> = left_new
        .into_iter()
        .chain(bypass_new)
        .map(|row| indexed_equation(row, domain, dimension))
        .collect();
    removed.sort_by_key(|row| row.index);
    added.sort_by_key(|row| row.index);

    let mut unmatched = BTreeMap::new();
    for (append, rows) in [(false, &removed), (true, &added)] {
        for row in rows {
            let Some(name) = row.name.as_deref() else {
                continue;
            };
            if names[name].iter().any(Vec::is_empty) {
                continue;
            }
            let group = unmatched.entry(name).or_insert_with(|| UnmatchedSameName {
                name: name.into(),
                dimension: dimension.map(str::to_owned),
                removed: Vec::new(),
                added: Vec::new(),
            });
            if append {
                group.added.push(row.clone());
            } else {
                group.removed.push(row.clone());
            }
        }
    }
    let unmatched = unmatched.into_values().collect();
    (added, removed, changes, unmatched)
}
fn pair_changed<'a>(
    removed: Vec<&PairingRow<'a>>,
    added: Vec<&PairingRow<'a>>,
    domain: &str,
    dimension: Option<&str>,
) -> (
    Vec<EquationChange>,
    Vec<&'a EquationRow>,
    Vec<&'a EquationRow>,
) {
    if removed.is_empty() || added.is_empty() {
        return (
            Vec::new(),
            removed.iter().map(|item| item.row).collect(),
            added.iter().map(|item| item.row).collect(),
        );
    }
    let mut used_r = vec![false; removed.len()];
    let mut used_a = vec![false; added.len()];
    let mut changes = Vec::new();
    for (i, j) in near_equations::matches(&removed, &added) {
        used_r[i] = true;
        used_a[j] = true;
        changes.push(equation_change(
            removed[i].row,
            added[j].row,
            domain,
            dimension,
        ));
    }
    changes.sort_by_key(|c| (c.index_old, c.index_new));
    let leftover_removed: Vec<&'a EquationRow> = removed
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !used_r[*i])
        .map(|(_, e)| e.row)
        .collect();
    let leftover_added: Vec<&'a EquationRow> = added
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !used_a[*i])
        .map(|(_, e)| e.row)
        .collect();
    (changes, leftover_removed, leftover_added)
}
fn push_equation_sections(
    lines: &mut Vec<String>,
    heading: &str,
    changed: &[EquationChange],
    unmatched: &[UnmatchedSameName],
    added: &[IndexedEquation],
    removed: &[IndexedEquation],
) {
    if !changed.is_empty() {
        lines.push(String::new());
        lines.push(format!("{heading} Changed equations"));
        for equation in changed {
            lines.push(format_changed_equation(equation));
        }
    }
    if !unmatched.is_empty() {
        lines.push(String::new());
        lines.push(format!("{heading} Unmatched same name"));
        for group in unmatched {
            lines.push(format!("- `{}`", markdown_escape(&group.name)));
            for eq in &group.removed {
                lines.push(format!("  - removed {}", format_equation_row(eq)));
            }
            for eq in &group.added {
                lines.push(format!("  - added {}", format_equation_row(eq)));
            }
        }
    }
    if !added.is_empty() {
        lines.push(String::new());
        lines.push(format!("{heading} Added equations"));
        for eq in added {
            lines.push(format_listed_equation(eq));
        }
    }
    if !removed.is_empty() {
        lines.push(String::new());
        lines.push(format!("{heading} Removed equations"));
        for eq in removed {
            lines.push(format_listed_equation(eq));
        }
    }
}

fn dimension_suffix(dimension: Option<&str>) -> String {
    match dimension {
        Some(name) => format!(" (dimension `{}`)", markdown_escape(name)),
        None => String::new(),
    }
}

fn format_changed_equation(change: &EquationChange) -> String {
    let old_label = equation_label(change.name_old.as_deref(), &change.tags_old);
    let new_label = equation_label(change.name_new.as_deref(), &change.tags_new);
    let suffix = dimension_suffix(change.dimension.as_deref());
    let head = if old_label.is_empty() && new_label.is_empty() && suffix.is_empty() {
        format!("- [{} -> {}]", change.index_old, change.index_new)
    } else if old_label.is_empty() && new_label.is_empty() {
        format!("- [{} -> {}]{suffix}", change.index_old, change.index_new)
    } else {
        format!(
            "- [{} -> {}] {} -> {}{suffix}",
            change.index_old,
            change.index_new,
            side_label(&old_label),
            side_label(&new_label)
        )
    };
    format!("{head}\n  `{}`\n  `{}`", change.text_old, change.text_new)
}

fn format_listed_equation(row: &IndexedEquation) -> String {
    let label = equation_label(row.name.as_deref(), &row.tags);
    let suffix = dimension_suffix(row.dimension.as_deref());
    if label.is_empty() && suffix.is_empty() {
        format!("- [{}] `{}`", row.index, row.text)
    } else if label.is_empty() {
        format!("- [{}]{suffix}\n  `{}`", row.index, row.text)
    } else {
        format!("- [{}] {label}{suffix}\n  `{}`", row.index, row.text)
    }
}

fn format_equation_row(row: &IndexedEquation) -> String {
    let tags = distinguishing_tags(&row.tags);
    let suffix = dimension_suffix(row.dimension.as_deref());
    if suffix.is_empty() {
        if tags.is_empty() {
            format!("[{}] `{}`", row.index, row.text)
        } else {
            format!("[{}] {tags} `{}`", row.index, row.text)
        }
    } else if tags.is_empty() {
        format!("[{}]{suffix} `{}`", row.index, row.text)
    } else {
        format!("[{}] {tags}{suffix} `{}`", row.index, row.text)
    }
}

fn side_label(label: &str) -> String {
    if label.is_empty() {
        "`unnamed`".to_string()
    } else {
        label.to_string()
    }
}

fn equation_label(name: Option<&str>, tags: &BTreeMap<String, String>) -> String {
    let mut parts = Vec::new();
    if let Some(name) = name {
        parts.push(format!("`{}`", markdown_escape(name)));
    }
    let tags = distinguishing_tags(tags);
    if !tags.is_empty() {
        parts.push(tags);
    }
    parts.join(" ")
}

fn distinguishing_tags(tags: &BTreeMap<String, String>) -> String {
    tags.iter()
        .filter(|(key, _)| key.as_str() != "name")
        .map(|(key, value)| {
            if value.is_empty() {
                format!("[{}]", markdown_escape(key))
            } else {
                format!("[{}={}]", markdown_escape(key), markdown_escape(value))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::language::parser::parse;

    #[test]
    fn changed_symbols_select_their_own_written_rows_in_one_pass_per_side() {
        // Both provenance and typed details must use the matching name
        // and execution, even when an editable copy reorders its records.
        for count in [1, 9, 67] {
            let rows = |kind: &str| {
                (0..count)
                    .map(|n| format!("{kind} x{n};\n"))
                    .collect::<String>()
            };
            for reverse in [false, true] {
                let old = parse(&rows("var"));
                let mut new = parse(&rows("parameters"));
                if reverse {
                    new.written_declarations.reverse();
                }
                WRITTEN_ROWS.set(0);
                let diff = compare_models(&old, &new);
                let inspected = WRITTEN_ROWS.get();
                assert_eq!(diff.symbols_changed.len(), count);
                for (index, change) in diff.symbols_changed.iter().enumerate() {
                    let expected = change.name[1..].parse::<usize>().unwrap();
                    let row = diff
                        .semantic
                        .rows
                        .iter()
                        .find(|row| row.pointer == format!("/symbols_changed/{index}"))
                        .unwrap();
                    for side in [&row.before, &row.after] {
                        let proof = side.as_ref().unwrap().provenance.as_ref().unwrap();
                        assert_eq!(proof.statement_id, Some(expected), "{index} {reverse}");
                    }
                    assert!(
                        row.fields
                            .iter()
                            .any(|f| f.name == "written_kind" && f.changed)
                    );
                }
                assert!(
                    inspected <= old.written_declarations.len() + new.written_declarations.len(),
                    "{inspected} declaration rows inspected for {count} changes"
                );
            }
        }
    }

    #[test]
    fn type_changes_count_each_variable_only_in_its_final_dimension() {
        use crate::engine::language::model::FINAL_TYPE_EVENT_VISITS;
        // Rechecking type events per list and dimension was quadratic.
        // A round trip through parameters removes the written dimension.
        for count in [1, 4, 37] {
            let dims: Vec<_> = (0..count).map(|i| format!("h{i}")).collect();
            let mut source = format!("heterogeneity_dimension {}; var y; ", dims.join(","));
            for d in dims.iter().rev() {
                source.push_str(&format!("var(heterogeneity={d}) x{d} z{d}; "));
            }
            source.push_str("change_type(parameters) xh0; change_type(var) xh0;");
            let model = crate::parse(&source);
            FINAL_TYPE_EVENT_VISITS.set(0);
            let (_, counts) = SymbolTable::collect(&model);
            let visits = FINAL_TYPE_EVENT_VISITS.get();
            assert_eq!(counts.n_endogenous, 2);
            assert_eq!(counts.heterogeneity_dimensions.len(), count);
            for (i, dimension) in counts.heterogeneity_dimensions.iter().enumerate() {
                assert_eq!(dimension.dimension, dims[i]);
                assert_eq!(dimension.n_endogenous, if i == 0 { 1 } else { 2 });
            }
            assert!(
                visits <= model.symbol_type_events.len(),
                "{visits} event visits for {count} dimensions"
            );
        }
    }

    #[test]
    fn comparison_keeps_each_names_memberships_on_edited_models() {
        // Without an event, a public model can have the same spelling
        // on several lists. Its primary kind must not hide another list.
        for count in [1, 3, 16] {
            let mut names: Vec<_> = (0..count).map(|n| format!("x{n}")).collect();
            let vars = names.join(" ");
            let mut left = parse(&format!("var {vars};"));
            left.symbol_type_events.clear();
            left.parameters = left.endogenous.clone();
            names.reverse();
            let mut right = parse(&format!("varexo {}; var {vars};", names.join(" ")));
            right.symbol_type_events.clear();
            NAME_COPIES.set(0);
            let diff = compare_models(&left, &right);
            names.sort();
            assert_eq!(diff.common_endogenous, names);
            assert_eq!(diff.added_exogenous, names);
            assert_eq!(diff.removed_parameters, names);
            assert!(diff.symbols_changed.is_empty());
            assert_eq!(
                NAME_COPIES.get(),
                3 * count,
                "one spelling per returned group"
            );
        }
    }

    #[test]
    fn change_rows_share_the_same_final_symbol_table() {
        // A sorted name is global to its side. Reindexing per change family
        // wasted work and risks using a different declaration for a row.
        for count in [1, 7, 80] {
            let names: Vec<_> = (0..count).map(|i| format!("x{i}")).collect();
            for change in ["same", "reorder", "rename", "retype"] {
                let left = parse(&format!("var {}; parameters p;", names.join(" ")));
                let mut after = names.clone();
                let last = after.pop().unwrap();
                let mut params = vec!["p".to_string()];
                match change {
                    "rename" => after.push("other".to_owned()),
                    "retype" => params.push(last.clone()),
                    "reorder" => after.insert(0, last.clone()),
                    _ => after.push(last.clone()),
                }
                let vars = if after.is_empty() {
                    String::new()
                } else {
                    format!("var {};", after.join(" "))
                };
                let right = parse(&format!("{vars} parameters {};", params.join(" ")));
                SYMBOL_SIDES.set(0);
                SYMBOL_TABLES.set(0);
                let diff = compare_models(&left, &right);
                assert_eq!(
                    diff.added_endogenous,
                    if change == "rename" {
                        vec!["other"]
                    } else {
                        vec![]
                    },
                    "{count}: {change}"
                );
                let removed = matches!(change, "rename" | "retype");
                assert_eq!(
                    diff.removed_endogenous,
                    if removed { vec![last.as_str()] } else { vec![] },
                    "{count}: {change}"
                );
                assert_eq!(
                    diff.symbols_changed.len(),
                    usize::from(change == "retype"),
                    "{count}: {change}"
                );
                if change == "retype" {
                    let row = &diff.symbols_changed[0];
                    assert_eq!(row.name, last);
                    assert_eq!(row.before.kind, "var");
                    assert_eq!(row.after.kind, "parameters");
                    assert!(
                        diff.semantic
                            .rows
                            .iter()
                            .any(|r| r.name == last && r.pointer == "/symbols_changed/0")
                    );
                }
                assert_eq!(SYMBOL_TABLES.get(), 2, "{count}: {change}");
                // Equal labels and types used to allocate both presentation
                // records for every common name on each comparison.
                assert_eq!(
                    SYMBOL_SIDES.get(),
                    2 * diff.symbols_changed.len(),
                    "{count}: {change}"
                );
            }
        }
    }

    const MODEL_A: &str = r#"
var c k;
varexo e;
parameters betta alpha delta;
betta = 0.99;
alpha = 0.33;
delta = 0.025;
model;
c = betta*c(+1);
k = (1-delta)*k(-1) + e;
end;
"#;

    const MODEL_B: &str = r#"
var c n;
varexo u;
parameters betta rho;
betta = 0.99;
rho = 0.9;
model;
c = betta*c(+1);
n = rho*n(-1) + u;
end;
"#;

    fn json_has_ss_key(v: &Value) -> bool {
        fn walk(v: &Value) -> bool {
            match v {
                Value::Object(map) => map.keys().any(|k| {
                    let lower = k.to_ascii_lowercase();
                    lower.contains("steady_state")
                        || lower.contains("steadystate")
                        || lower.contains("computed")
                        || walk(&map[k])
                }),
                Value::Array(items) => items.iter().any(walk),
                _ => false,
            }
        }
        walk(v)
    }

    #[test]
    fn comparison_projects_each_sides_equations_once_including_local_references() {
        // Pairing, timing and local references used to rebuild all rows for
        // each projection, including on sides with no affected references.
        use crate::engine::analysis::equations::EQUATION_FACT_BUILDS;
        for size in [1, 7, 80] {
            let make = |value| {
                let mut text = format!("var y; model; #offset={value};");
                for i in 0..size {
                    text.push_str(&format!("[name='rule{i}'] y=offset+{i};"));
                }
                text.push_str("end;");
                parse(&text)
            };
            let before = make(1);
            for value in [1, 2] {
                let after = make(value);
                EQUATION_FACT_BUILDS.set(0);
                let diff = compare_models(&before, &after);
                assert_eq!(diff.input_counts.0.n_equations, size);
                assert_eq!(diff.input_counts.1.n_equations, size);
                assert!(diff.changed_equations.is_empty());
                assert_eq!(diff.semantic.references.is_empty(), value == 1);
                assert_eq!(
                    EQUATION_FACT_BUILDS.get(),
                    2,
                    "{size} equations, local={value}"
                );
            }
        }
    }

    #[test]
    fn same_model_has_common_names_no_adds() {
        let model = parse(MODEL_A);
        let diff = compare_models(&model, &model);
        assert!(!diff.common_endogenous.is_empty());
        assert!(!diff.common_parameters.is_empty());
        assert!(diff.added_endogenous.is_empty());
        assert!(diff.removed_endogenous.is_empty());
        assert!(diff.changed_parameter_values.is_empty());
        assert!(!json_has_ss_key(&diff.to_json()));
    }

    #[test]
    fn different_models_have_added_or_removed() {
        let a = parse(MODEL_A);
        let b = parse(MODEL_B);
        let diff = compare_models(&a, &b);
        let json = diff.to_json();
        assert!(json.get("added_endogenous").is_some());
        assert!(json.get("removed_endogenous").is_some());
        assert!(json.get("added_parameters").is_some());
        assert!(json.get("removed_parameters").is_some());
        assert!(json.get("added_equations").is_some());
        assert!(json.get("removed_equations").is_some());
        assert!(
            !diff.added_endogenous.is_empty()
                || !diff.removed_endogenous.is_empty()
                || !diff.added_equations.is_empty()
                || !diff.removed_equations.is_empty(),
            "expected declaration or equation differences"
        );
        assert!(!json_has_ss_key(&json));
        assert!(json.get("changed_steady_state_values").is_none());
    }

    #[test]
    fn parameter_value_change_is_reported() {
        let a = parse(MODEL_A);
        let mutated = MODEL_A.replacen("0.99", "0.95", 1);
        let b = parse(&mutated);
        let diff = compare_models(&a, &b);
        assert!(
            diff.changed_parameter_values
                .iter()
                .any(|p| p.name == "betta"),
            "expected betta in {:?}",
            diff.changed_parameter_values
        );
        assert!(!json_has_ss_key(&diff.to_json()));
        assert!(diff.to_markdown().contains("betta"));
    }

    #[test]
    fn compare_json_has_indexed_equations_no_commons() {
        let a = parse(MODEL_A);
        let b = parse(MODEL_B);
        let json = compare_models(&a, &b).to_json();
        assert!(json.get("common_equations").is_none());
        assert!(json.get("markdown").and_then(|v| v.as_str()).is_some());
        for key in ["added_equations", "removed_equations"] {
            let rows = json[key].as_array().expect(key);
            for row in rows {
                assert!(
                    row.get("index").and_then(|v| v.as_u64()).is_some(),
                    "{key} {row}"
                );
                assert!(
                    row.get("text").and_then(|v| v.as_str()).is_some(),
                    "{key} {row}"
                );
            }
        }
        let blob = json.to_string();
        assert!(
            !blob.contains("c = betta*c(+1)") && !blob.contains("c=betta*c(+1)"),
            "common Euler must be absent from compare JSON: {blob}"
        );
        assert!(
            json["changed_equations"]
                .as_array()
                .expect("changed")
                .is_empty()
        );
        let added = json["added_equations"].as_array().expect("added");
        let removed = json["removed_equations"].as_array().expect("removed");
        assert_eq!(added.len(), 1);
        assert_eq!(added[0]["index"], 1);
        assert_eq!(added[0]["text"], "n = rho*n(-1)+u");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0]["index"], 1);
        assert_eq!(removed[0]["text"], "k =(1-delta)*k(-1)+e");
        let md = json["markdown"].as_str().expect("markdown");
        assert!(md.contains("[1]"), "markdown must show indexes: {md}");
    }

    #[test]
    fn compare_skips_locals_and_static() {
        let base = "\
var y x;
model;
# helper = 1;
[static] x = 0;
y = 1;
end;
";
        let edited = base.replace("y = 1;", "y = 2;");
        let json = compare_models(&parse(base), &parse(&edited)).to_json();
        let blob = json.to_string();
        assert!(!blob.contains("helper"), "locals must be omitted: {blob}");
        assert!(!blob.contains("x = 0"), "[static] must be omitted: {blob}");
        let changed = json["changed_equations"].as_array().expect("changed");
        assert_eq!(changed.len(), 1, "{json}");
        assert_eq!(changed[0]["index_old"], 0);
        assert_eq!(changed[0]["index_new"], 0);
        assert_eq!(changed[0]["text_old"].as_str().expect("old"), "y = 1");
        assert_eq!(changed[0]["text_new"].as_str().expect("new"), "y = 2");
        let md = json["markdown"].as_str().expect("markdown");
        assert!(md.contains("[0 -> 0]"), "changed indexes in markdown: {md}");
    }

    #[test]
    fn compare_near_match_keeps_index_zero() {
        let a = "var y;\nmodel;\ny = 0.5*y(-1);\nend;\n";
        let b = "var y;\nmodel;\ny = 0.6*y(-1);\nend;\n";
        let json = compare_models(&parse(a), &parse(b)).to_json();
        assert!(json.get("common_equations").is_none());
        let changed = json["changed_equations"].as_array().expect("changed");
        assert_eq!(changed.len(), 1, "{json}");
        assert_eq!(changed[0]["index_old"], 0);
        assert_eq!(changed[0]["index_new"], 0);
        assert_eq!(json["added_equations"].as_array().unwrap().len(), 0);
        assert_eq!(json["removed_equations"].as_array().unwrap().len(), 0);
    }
}
