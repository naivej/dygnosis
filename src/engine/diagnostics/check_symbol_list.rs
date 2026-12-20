//! Trailing / `osr_params` symbol lists: undeclared, wrong type, `stoch_simul` duplicates.

use std::collections::{HashMap, HashSet};

use crate::engine::diagnostics::{Diagnostic, Severity};
use crate::engine::language::expr::ExprKind;
use crate::engine::language::intern::Name;
use crate::engine::language::model::{Equation, Model};

/// The types one command's list accepts. 7.1 builds its aux-prefix regex from
/// these types, so the set decides two things at once: what a name must be, and
/// which undeclared spellings are passed over as possible auxiliary names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Allowed {
    /// `stoch_simul`, `estimation`, `calib_smoother`, `ramsey_policy`,
    /// `discretionary_policy`, `osr`, `ms_irf`, `plot_conditional_forecast`,
    /// `forecast`, and the four decomposition commands that share the set.
    Endogenous,
    /// `rplot`, `dynasave`, `dynatype`: the endogenous plus plain `varexo`.
    EndogenousExogenous,
    /// `plot_shock_decomposition`: the endogenous plus the names an `epilogue`
    /// block writes.
    EndogenousEpilogue,
    /// `osr_params`.
    Parameter,
}

impl Allowed {
    /// Whether 7.1's regex carries the `AUX_ENDO_` / `LOG_` arms. Their
    /// `regex_str` appends those two only when `endogenous` is among the types.
    fn allows_endogenous(self) -> bool {
        self != Self::Parameter
    }
}

pub fn check_symbol_list(model: &Model) -> Vec<Diagnostic> {
    if model.command_symbols.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // `removeDuplicates` runs at parse, before `SymbolList::checkPass`. A
    // duplicate still warns after an auxiliary-name hit stops that list.
    warn_stoch_duplicates(model, &mut out);
    let declared = declared_names(model);
    let mut endogenous: HashSet<Name> = model
        .final_endogenous()
        .into_iter()
        .map(|d| d.name)
        .collect();
    // Symbol lists read the final type. Deterministic and heterogeneous
    // exogenous names are separate types from ordinary `varexo`.
    let mut endogenous_exogenous = endogenous.clone();
    endogenous_exogenous.extend(
        model
            .final_decls(&["varexo"])
            .into_iter()
            .filter(|d| model.final_heterogeneity(d).is_none())
            .map(|d| d.name),
    );
    let mut endogenous_epilogue = endogenous.clone();
    endogenous_epilogue.extend(model.epilogue.iter().map(|a| a.name));
    let mut parameters: HashSet<Name> = model
        .final_parameters()
        .into_iter()
        .filter(|d| model.final_heterogeneity(d).is_none())
        .map(|d| d.name)
        .collect();
    // Generated parameters have type events but no written declaration.
    let heterogeneous: HashSet<Name> = model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .filter(|decl| model.final_heterogeneity(decl).is_some())
        .map(|decl| decl.name)
        .collect();
    let final_types: HashMap<_, _> = model
        .symbol_type_events
        .iter()
        .map(|event| (event.name, event.kind))
        .collect();
    for (name, kind) in final_types {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if heterogeneous.contains(&name) {
            continue;
        }
        match kind.as_str() {
            "parameters" => {
                parameters.insert(name);
            }
            "var" => {
                endogenous.insert(name);
                endogenous_exogenous.insert(name);
                endogenous_epilogue.insert(name);
            }
            "varexo" => {
                endogenous_exogenous.insert(name);
            }
            _ => {}
        }
    }
    // 7.1's aux hit returns from `checkPass` outright, so the rest of that
    // statement's list is never read. Remembering only that one statement keeps
    // the later statements' lists in play. The duplicate warning above is not
    // one of those class results.
    let mut stopped: Option<u32> = None;

    for sym in &model.command_symbols {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if stopped == Some(sym.list_id) {
            continue;
        }

        let (label, prefix, allowed) = row_for(&sym.command);
        let name = model.name(sym.name);
        if !declared.contains(&sym.name) {
            if aux_rewrite_prefix(name, allowed.allows_endogenous()) {
                out.push(Diagnostic::new(
                    sym.span,
                    Severity::Warning,
                    "W186",
                    format!("symbol_list variable {name} has not yet been declared. This is being ignored because the variable name corresponds to a possible auxiliary variable name."),
                ));
                stopped = Some(sym.list_id);
                continue;
            }
            out.push(Diagnostic::new(
                sym.span,
                Severity::Error,
                "E239",
                format!("{prefix}: Variable {name} was not declared."),
            ));
            stopped = Some(sym.list_id);
            continue;
        }
        let set = match allowed {
            Allowed::Endogenous => &endogenous,
            Allowed::EndogenousExogenous => &endogenous_exogenous,
            Allowed::EndogenousEpilogue => &endogenous_epilogue,
            Allowed::Parameter => &parameters,
        };
        if !set.contains(&sym.name) {
            out.push(Diagnostic::new(
                sym.span,
                Severity::Error,
                "E240",
                format!("{prefix}: Variable {name} is not one of {label}"),
            ));
            stopped = Some(sym.list_id);
        }
    }
    out
}

fn warn_stoch_duplicates(model: &Model, out: &mut Vec<Diagnostic>) {
    let mut seen = HashSet::new();
    for sym in &model.command_symbols {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        if sym.command != "stoch_simul" || seen.insert((sym.list_id, sym.name)) {
            continue;
        }
        let name = model.name(sym.name);
        out.push(Diagnostic::new(
            sym.span,
            Severity::Warning,
            "W202",
            format!(
                "In stoch_simul: {name} found more than once in symbol list. Removing all but first occurrence."
            ),
        ));
    }
}

/// One command's list row: the label their sentence prints for the allowed
/// types, the command word the sentence itself carries, and that set.
///
/// The label is data, not a branch: four labels sit under **E240**, and one
/// command's command word differs from the word its own statement is spelled
/// with (`osr_params` prints `osr: `).
fn row_for(command: &str) -> (&'static str, &str, Allowed) {
    let (allowed, label) = match command {
        "rplot" | "dynasave" | "dynatype" => {
            (Allowed::EndogenousExogenous, "{endogenous, exogenous}")
        }
        "plot_shock_decomposition" => (Allowed::EndogenousEpilogue, "{endogenous, epilogue}"),
        "osr_params" => (Allowed::Parameter, "{parameter}"),
        _ => (Allowed::Endogenous, "{endogenous}"),
    };
    let prefix = if command == "osr_params" {
        "osr"
    } else {
        command
    };
    (label, prefix, allowed)
}

/// Every name kind their symbol table holds that a list can name.
///
/// An expression such as `p=mloc` registers a native local. A native MATLAB
/// assignment head or top-level `# mloc=3` does not register that name.
/// A `#` definition
/// **inside** the model block is one of those kinds: their `modelLocalVariable`
/// is a type of its own, and `model.equations` carries it as a local row.
fn declared_names(model: &Model) -> HashSet<Name> {
    model
        .endogenous
        .iter()
        .chain(&model.exogenous)
        .chain(&model.deterministic_exogenous)
        .chain(&model.parameters)
        .chain(&model.predetermined)
        .chain(&model.excluded_endogenous)
        .chain(&model.model_local_variables)
        .map(|d| d.name)
        .chain(model.var_removed.iter().map(|row| row.name))
        .chain(model.epilogue.iter().map(|a| a.name))
        .chain(model.trend_vars.iter().map(|t| t.name))
        .chain(model.external_function_names.iter().copied())
        .chain(model.mod_file_locals.iter().copied())
        .chain(model.symbol_type_events.iter().map(|event| event.name))
        .chain(
            model
                .equations
                .iter()
                .filter_map(|eq| model_local_name(model, eq)),
        )
        .chain(model.steady_state_equations.iter().filter_map(|eq| {
            match &model.exprs.get(eq.lhs_expr?).kind {
                ExprKind::Ident { name, .. } => Some(*name),
                _ => None,
            }
        }))
        .collect()
}

#[cfg(all(test, feature = "mcp-reuse"))]
#[test]
fn commands_without_a_symbol_list_skip_all_type_tables() {
    // A bare command allocated sets for every final symbol type. Adding
    // a list must still check its members and preserve duplicate warnings.
    use crate::retained_memory::{Owner, Scope};
    for n in [1, 47, 331] {
        let names = (0..n)
            .map(|i| format!("x{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let head = format!("var {names}; parameters alpha; stoch_simul(order=1,noprint)");
        for (tail, codes) in [
            (" x0 x0 other", vec!["W202", "E239"]),
            (" AUX_ENDO_1 other", vec!["W186"]),
            (" alpha", vec!["E240"]),
            ("", Vec::new()),
        ] {
            let model = crate::parse(&format!("{head}{tail};"));
            let owner = Owner::new();
            let rows = {
                let _scope = Scope::enter(owner.clone());
                check_symbol_list(&model)
            };
            assert!(
                rows.iter().map(|d| d.code.as_str()).eq(codes),
                "{n} {tail} {rows:?}"
            );
            if tail.is_empty() {
                assert_eq!(owner.peak_bytes(), Owner::new().peak_bytes(), "{n} symbols");
            }
        }
    }
}

/// The name one `#` definition row binds: the identifier its left-hand side
/// carries.
fn model_local_name(model: &Model, eq: &Equation) -> Option<Name> {
    if !eq.is_local {
        return None;
    }
    match &model.exprs.get(eq.lhs_expr?).kind {
        ExprKind::Ident { name, .. } => Some(*name),
        _ => None,
    }
}

/// Whether an undeclared spelling is one their regex passes over. The two
/// always-present arms are theirs; the other two come with an endogenous set.
fn aux_rewrite_prefix(name: &str, allows_endogenous: bool) -> bool {
    name.starts_with("AUX_EXPECT_")
        || name.starts_with("MULT_")
        || (allows_endogenous && (name.starts_with("AUX_ENDO_") || name.starts_with("LOG_")))
}
