//! Shared timing facts after the predetermined-variable convention conversion.
//! The expression tree and diagnostic readers retain their written offsets.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::engine::language::intern::{Interner, Name};
use crate::engine::language::model::{Equation, FinalSymbolTypes, Model};

/// Combined dynamic lead/lag class. This is not a solver classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingClass {
    Static,
    Predetermined,
    ForwardLooking,
    Mixed,
}

impl TimingClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Predetermined => "predetermined",
            Self::ForwardLooking => "forward-looking",
            Self::Mixed => "mixed",
        }
    }
}

/// Dynamic offsets after convention conversion, before other transformations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimingInfo {
    pub class: TimingClass,
    pub offsets: Vec<i32>,
    /// A valid predetermined_variables declaration selects the convention.
    /// The declaration remains active even when there is no dynamic use.
    pub predetermined_convention: bool,
}

#[derive(Debug)]
pub(crate) struct TimingAnalysis {
    marked: HashSet<Name>,
    // Semantic tokens may compare spellings across different model owners.
    // Keep the associated interner, never reuse a Name across those owners.
    intern: Interner,
    variables: HashMap<Name, TimingInfo>,
    dimensions: HashMap<Name, Name>,
    pub symbols: FinalSymbolTypes,
}

#[cfg(test)]
thread_local! { static TIMING_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

impl TimingAnalysis {
    pub(crate) fn for_model(model: &Model) -> Arc<Self> {
        model.timing_analysis.get_or_compute(|| Self::new(model))
    }

    fn new(model: &Model) -> Self {
        #[cfg(test)]
        TIMING_BUILDS.update(|n| n + 1);
        // A valid later mark restores the convention after a successful type
        // change cleared it. Captured contexts, unlike spans, order macro copies.
        let marked = model
            .predetermined
            .iter()
            .filter(|decl| {
                model.symbol_kind_in_context(decl.name, decl.symbol_type_context) == Some("var")
                    && !model.heterogeneous_in_context(decl.name, decl.symbol_type_context)
                    && !model
                        .symbol_events_rev(decl.name)
                        .take_while(|(index, _)| *index >= decl.symbol_type_context.index())
                        .any(|(_, event)| event.kind.as_str() != "var")
            })
            .map(|decl| decl.name)
            .collect();
        let mut analysis = Self {
            marked,
            intern: model.intern.clone(),
            variables: HashMap::new(),
            dimensions: HashMap::new(),
            symbols: FinalSymbolTypes::collect(model),
        };
        let mut aggregate_offsets = Offsets::new(model, !model.equations.is_empty());
        for equation in &model.equations {
            if crate::engine::control::cancelled() {
                break;
            }
            analysis.record_aggregate(model, equation, &mut aggregate_offsets);
        }
        let declarations = analysis.symbols.declarations(model, &["var"]);
        analysis.variables.reserve(declarations.len());
        analysis.dimensions = declarations
            .iter()
            .filter_map(|declaration| {
                analysis
                    .symbols
                    .heterogeneity(declaration)
                    .map(|dimension| (declaration.name, dimension))
            })
            .collect();
        let mut heterogeneous_offsets = Offsets::new(model, !model.heterogeneous_models.is_empty());
        for block in &model.heterogeneous_models {
            if crate::engine::control::cancelled() {
                break;
            }
            for equation in &block.equations {
                if crate::engine::control::cancelled() {
                    break;
                }
                if !equation.static_tag {
                    model.visit_ident_refs(equation, &mut |reference| {
                        if analysis.dimensions.get(&reference.name) == Some(&block.dimension) {
                            heterogeneous_offsets.insert(reference.name, reference.timing);
                        }
                    });
                }
            }
        }
        for declaration in declarations {
            if crate::engine::control::cancelled() {
                break;
            }
            let name = declaration.name;
            let timing = if analysis.symbols.heterogeneity(declaration).is_none() {
                let mut timing = aggregate_offsets.classify(name);
                timing.predetermined_convention = analysis.is_predetermined(name);
                timing
            } else {
                heterogeneous_offsets.classify(name)
            };
            analysis.variables.insert(name, timing);
        }
        analysis
    }

    pub(crate) fn lookup(&self, spelling: &str) -> Option<&TimingInfo> {
        self.variables.get(&self.intern.lookup(spelling)?)
    }

    pub(crate) fn for_reference(&self, name: Name, dimension: Option<Name>) -> Option<&TimingInfo> {
        // A dimension equation can also use aggregate variables. Aggregate
        // equations never inherit the timing of a dimension variable.
        if dimension.is_none() && self.dimensions.contains_key(&name) {
            return None;
        }
        self.variables.get(&name)
    }

    fn aggregate(&self) -> impl Iterator<Item = &TimingInfo> {
        self.variables
            .iter()
            .filter_map(|(name, info)| (!self.dimensions.contains_key(name)).then_some(info))
    }

    pub fn aggregate_dynare_offset(&self, name: Name, written_offset: i32) -> i32 {
        if self.marked.contains(&name) {
            written_offset.saturating_sub(1)
        } else {
            written_offset
        }
    }

    /// Effective convention after accepted type changes, using the same mark
    /// selection as every converted aggregate identifier offset.
    pub(crate) fn is_predetermined(&self, name: Name) -> bool {
        self.marked.contains(&name)
    }

    fn record_aggregate(&self, model: &Model, equation: &Equation, offsets: &mut Offsets) {
        // Dynare shifts local definitions once, but does not shift or count
        // static-only replacement equations in dynamic timing.
        if equation.static_tag {
            return;
        }
        model.visit_ident_refs(equation, &mut |reference| {
            let dynare_offset = self.aggregate_dynare_offset(reference.name, reference.timing);
            offsets.insert(reference.name, dynare_offset);
        });
    }
}

/// One temporary word per interned name covers offsets -32 through 31.
/// Sparse models, large name tables and every other offset use the full
/// signed value. Neither table survives the timing walk.
struct Offsets {
    common: Vec<u64>,
    other: HashMap<Name, HashSet<i32>>,
}

impl Offsets {
    fn new(model: &Model, active: bool) -> Self {
        let names = model.intern.len();
        let limit = model
            .model_expression_uses
            .len()
            .saturating_mul(4)
            .clamp(256, 1 << 18);
        let dense = active && names <= limit;
        Self {
            common: vec![0; if dense { names } else { 0 }],
            other: HashMap::new(),
        }
    }

    fn insert(&mut self, name: Name, offset: i32) {
        if (-32..32).contains(&offset)
            && let Some(bits) = self.common.get_mut(name.index())
        {
            *bits |= 1 << (offset + 32);
        } else {
            self.other.entry(name).or_default().insert(offset);
        }
    }

    fn classify(&self, name: Name) -> TimingInfo {
        let mut bits = self.common.get(name.index()).copied().unwrap_or_default();
        let other = self.other.get(&name);
        let count = bits.count_ones() as usize + other.map_or(0, HashSet::len);
        let mut offsets = Vec::with_capacity(count.max(1));
        while bits != 0 {
            offsets.push(bits.trailing_zeros() as i32 - 32);
            bits &= bits - 1;
        }
        if let Some(other) = other {
            offsets.extend(other);
            offsets.sort_unstable();
        }
        let has_lead = offsets.last().is_some_and(|&offset| offset > 0);
        let has_lag = offsets.first().is_some_and(|&offset| offset < 0);
        let class = match (has_lead, has_lag) {
            (true, true) => TimingClass::Mixed,
            (true, false) => TimingClass::ForwardLooking,
            (false, true) => TimingClass::Predetermined,
            (false, false) => TimingClass::Static,
        };
        if offsets.is_empty() {
            offsets.push(0);
        }
        TimingInfo {
            class,
            offsets,
            predetermined_convention: false,
        }
    }
}

/// Shared display classes: ordinary names use their aggregate model; dimension
/// names use only blocks of their own dimension.
pub fn classify_variable_timing(model: &Model) -> HashMap<String, TimingInfo> {
    match Arc::try_unwrap(TimingAnalysis::for_model(model)) {
        Ok(facts) => facts
            .variables
            .into_iter()
            .map(|(name, info)| (model.name(name).to_owned(), info))
            .collect(),
        Err(shared) => shared
            .variables
            .iter()
            .map(|(&name, info)| (model.name(name).to_owned(), info.clone()))
            .collect(),
    }
}

/// Aggregate endogenous, timing-class, and varexo counts. No BK; no Python labels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StructureSummary {
    pub endogenous: usize,
    pub predetermined: usize,
    pub forward_looking: usize,
    pub static_vars: usize,
    pub varexo: usize,
    pub max_lead: i32,
    pub max_lag: i32,
}

/// Predetermined / forward-looking / static counts for the aggregate model.
pub fn structure_summary(model: &Model) -> StructureSummary {
    let analysis = TimingAnalysis::for_model(model);
    let mut predetermined = 0;
    let mut forward_looking = 0;
    let mut static_vars = 0;
    let mut max_lead = 0;
    let mut max_lag = 0;
    for info in analysis.aggregate() {
        if crate::engine::control::cancelled() {
            break;
        }
        match info.class {
            TimingClass::Static => static_vars += 1,
            TimingClass::Predetermined => predetermined += 1,
            TimingClass::ForwardLooking => forward_looking += 1,
            TimingClass::Mixed => {
                predetermined += 1;
                forward_looking += 1;
            }
        }
        for &o in &info.offsets {
            if crate::engine::control::cancelled() {
                break;
            }
            if o > max_lead {
                max_lead = o;
            }
            if o < max_lag {
                max_lag = o;
            }
        }
    }
    StructureSummary {
        endogenous: analysis
            .symbols
            .declarations(model, &["var"])
            .into_iter()
            .filter(|decl| analysis.symbols.heterogeneity(decl).is_none())
            .count(),
        predetermined,
        forward_looking,
        static_vars,
        varexo: analysis
            .symbols
            .declarations(model, &["varexo", "varexo_det"])
            .into_iter()
            .filter(|decl| analysis.symbols.heterogeneity(decl).is_none())
            .count(),
        max_lead,
        max_lag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn timing_uses_interned_names_and_retains_each_offset_list_once() {
        // Long spellings and long lead/lag lists used to be duplicated for
        // aggregate names. Neither should survive twice in a checked model.
        use crate::retained_memory::{Owner, Scope};
        for n in [1, 7, 53] {
            let measure = |suffix: &str, extent: i32| {
                let names: Vec<_> = (0..n).map(|i| format!("v{i}{suffix}")).collect();
                let body: String = names
                    .iter()
                    .map(|name| {
                        let rhs = (-extent..=extent)
                            .map(|t| format!("{name}({t})"))
                            .collect::<Vec<_>>()
                            .join("+");
                        format!("{name}={rhs};\n")
                    })
                    .collect();
                let model = crate::parse(&format!("var {}; model; {body} end;", names.join(" ")));
                let owner = Owner::new();
                let timing = {
                    let _scope = Scope::enter(Arc::clone(&owner));
                    TimingAnalysis::for_model(&model)
                };
                let classes = classify_variable_timing(&model);
                let expected = (-extent..=extent).collect::<Vec<_>>();
                for name in &names {
                    assert_eq!(classes[name].offsets, expected);
                    assert_eq!(classes[name].class, TimingClass::Mixed);
                }
                let live = owner.bytes();
                drop(timing);
                live
            };
            let ordinary = measure("", 1);
            assert_eq!(measure(&"q".repeat(47), 1), ordinary, "copied names at {n}");
            let many = measure("", 27);
            assert!(
                many <= ordinary + n * 64 * std::mem::size_of::<i32>(),
                "duplicate timing lists at {n}: {ordinary} to {many}"
            );
        }
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn ordinary_offsets_do_not_allocate_a_set_for_every_equation_name() {
        // Each common lead/lag used to need a second, temporary hash
        // allocation per name on top of the timing facts kept for clients.
        use crate::retained_memory::{Owner, Scope};
        for n in [64, 257, 1025] {
            let names: Vec<_> = (0..n).map(|i| format!("v{i}")).collect();
            let body: String = names
                .iter()
                .map(|x| format!("{x}={x}(-1)+{x}(1)+{x}(-1);\n"))
                .collect();
            let model = crate::parse(&format!("var {}; model; {body} end;", names.join(" ")));
            let owner = Owner::new();
            let timing = {
                let _scope = Scope::enter(Arc::clone(&owner));
                TimingAnalysis::for_model(&model)
            };
            for name in &names {
                assert_eq!(timing.lookup(name).unwrap().offsets, [-1, 0, 1]);
            }
            let temporary = owner.peak_bytes().saturating_sub(owner.bytes());
            assert!(
                temporary < n * 64,
                "{temporary} temporary bytes for {n} variables"
            );
        }
    }

    #[test]
    fn timing_offsets_are_distinct_sorted_and_shifted_before_classification() {
        // Repeated reads at the ends of the compact range must not wrap
        // or suppress offsets on either side, including after conversion.
        for start in [-257, -33, -32, -2, 0, 30, 31, 254] {
            for (mark, shift) in [("", 0), ("predetermined_variables y;", 1)] {
                let rhs = [start + 2, start, start + 1, start, start + 2]
                    .iter()
                    .map(|offset| format!("y({offset})"))
                    .collect::<Vec<_>>()
                    .join("+");
                let model = crate::parse(&format!("var y; {mark} model; y={rhs}; end;"));
                let mut expected = vec![
                    0 - shift,
                    start - shift,
                    start + 1 - shift,
                    start + 2 - shift,
                ];
                expected.sort_unstable();
                expected.dedup();
                assert_eq!(classify_variable_timing(&model)["y"].offsets, expected);
            }
        }
    }

    #[test]
    fn editor_and_agent_timing_share_only_completed_immutable_facts() {
        use crate::engine::{analysis, control};
        use std::sync::{Arc, atomic::AtomicBool};
        // Model details and equation queries used to walk the same offset
        // trees repeatedly. A cancelled walk cannot supply subsequent facts.
        for mark in ["", "predetermined_variables y;"] {
            for lag in [1, 2, 17] {
                let source = format!("var y; {mark} model; y=y(-{lag}); end;");
                let snapshot = analysis::snapshot(crate::parse(&source));
                let expected = structure_summary(&crate::parse(&source));
                let flag = Arc::new(AtomicBool::new(false));
                control::cancel_after(&flag, 3);
                assert!(control::run(Some(flag), || structure_summary(&snapshot)).is_err());
                TIMING_BUILDS.set(0);
                assert_eq!(structure_summary(&snapshot), expected);
                let rows = analysis::equations::equations(&snapshot);
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    analysis::model_info::model_info_json(&snapshot)["n_equations"],
                    1
                );
                assert_eq!(TIMING_BUILDS.get(), 1, "{source}");
                let mut owned = snapshot.as_ref().clone();
                assert_eq!(structure_summary(&owned), expected);
                owned.equations.clear();
                assert_eq!(structure_summary(&owned).max_lag, 0);
                assert_eq!(structure_summary(&snapshot), expected);
            }
        }
    }

    // Guards rescanning every type event for each heterogeneous declaration.
    #[test]
    fn timing_indexes_final_dimensions_in_one_event_pass() {
        use crate::engine::language::model::FINAL_TYPE_EVENT_VISITS;
        let names: Vec<_> = (0..128).map(|i| format!("x{i}")).collect();
        let equations: String = names
            .iter()
            .map(|name| format!("{name}={name}(-1);\n"))
            .collect();
        let model = crate::engine::language::parser::parse(&format!(
            "heterogeneity_dimension h;var(heterogeneity=h) {};model(heterogeneity=h);{equations}end;",
            names.join(" ")
        ));
        FINAL_TYPE_EVENT_VISITS.with(|count| count.set(0));
        let timing = TimingAnalysis::new(&model);
        assert!(timing.aggregate().next().is_none());
        for name in &names {
            assert_eq!(timing.lookup(name).unwrap().offsets, [-1, 0]);
        }
        assert_eq!(
            FINAL_TYPE_EVENT_VISITS.with(std::cell::Cell::get),
            model.symbol_type_events.len()
        );
    }
}
