//! Manual overrides used by the syntax build and its round-trip tests.

/// Short help for the semi-structural command, block, and operator names.
pub(crate) fn lookup(name: &str) -> Option<&'static str> {
    FAMILY_COMMAND_HELP
        .iter()
        .chain(FAMILY_OPERATOR_HELP)
        .find_map(|(key, help)| key.eq_ignore_ascii_case(name).then_some(*help))
}

const FAMILY_COMMAND_HELP: &[(&str, &str)] = &[
    (
        "heterogeneity_dimension",
        "Declare one or more heterogeneity dimension names.",
    ),
    (
        "heterogeneity",
        "Name the heterogeneity dimension on var, varexo, parameters, model, or shocks.",
    ),
    (
        "heterogeneity_load_steady_state",
        "Load a pre-computed heterogeneous steady state from a MAT file or a workspace variable.",
    ),
    (
        "heterogeneity_compute_steady_state",
        "Compute the heterogeneous steady state, optionally calibrating free parameters.",
    ),
    (
        "heterogeneity_solve",
        "Compute the linearized heterogeneous-agent solution.",
    ),
    (
        "heterogeneity_simulate",
        "Compute IRFs or a simulation for a heterogeneous-agent model.",
    ),
    (
        "var_model",
        "Select tagged model equations to form a VAR auxiliary model.",
    ),
    (
        "trend_component_model",
        "Select tagged model equations and targets to form a trend component auxiliary model.",
    ),
    (
        "var_expectation_model",
        "Define a named forecast using a VAR or trend component auxiliary model.",
    ),
    (
        "pac_model",
        "Define a PAC expectation model, optionally using a VAR or trend component auxiliary model.",
    ),
    (
        "pac_target_info",
        "Describe a named PAC target with target, auxname_target_nonstationary, and component rows. Each component needs auxname and kind; growth is optional for dd/dl and forbidden for ll.",
    ),
    (
        "deterministic_trends",
        "Specify deterministic trends in an independent block: deterministic_trends; variable(expression); ... end;",
    ),
];

const FAMILY_OPERATOR_HELP: &[(&str, &str)] = &[
    (
        "var_expectation",
        "Use the forecast from the named var_expectation_model in a model equation.",
    ),
    (
        "pac_expectation",
        "Use the expectation from the named pac_model in a model equation.",
    ),
    (
        "pac_target_nonstationary",
        "Use the nonstationary part of a composite target from the named pac_model.",
    ),
    (
        "SUM",
        "Integral of one contemporaneous heterogeneous endogenous variable in an aggregate model equation.",
    ),
];
