//! Accepted ordinary name slots and complete Rename decisions.
use super::*;
use crate::engine::language::model::SymbolKind;

pub(super) fn ordinary(kind: &str) -> bool {
    matches!(kind, "var" | "varexo" | "varexo_det" | "parameters")
}

fn renameable(kind: &str) -> bool {
    ordinary(kind) || matches!(kind, "trend_var" | "log_trend_var")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenRole {
    Excluded,
    Candidate,
    Declaration,
}

fn set_role(roles: &mut [TokenRole], range: &std::ops::Range<usize>, role: TokenRole) {
    let end = range.end.min(roles.len());
    if let Some(orders) = roles.get_mut(range.start..end) {
        for chunk in orders.chunks_mut(4096) {
            if crate::engine::control::cancelled() {
                break;
            }
            chunk.fill(role);
        }
    }
}

/// Dynare statements own their execution tokens. Native blocks and tokens
/// outside those statements have no Dynare symbol binding.
pub(super) fn token_roles(model: &Model) -> Vec<TokenRole> {
    let mut roles = vec![TokenRole::Excluded; model.expanded_tokens.len()];
    for statement in &model.statements {
        if crate::engine::control::cancelled() {
            break;
        }
        if !statement.native && statement.name != "verbatim" {
            set_role(&mut roles, &statement.token_range, TokenRole::Candidate);
        }
    }
    roles
}

/// Apply refusals, declarations and named slots to the same token roles.
/// Exclusion always takes priority, even for overlapping recovery records.
pub(super) fn site_roles(view: &SemanticModel) -> Vec<TokenRole> {
    let model = &view.model;
    let mut roles = token_roles(model);
    for (index, range) in &model.type_event_occurrences {
        if crate::engine::control::cancelled() {
            return roles;
        }
        if !view.accepted_events.contains(index) {
            set_role(&mut roles, range, TokenRole::Excluded);
            continue;
        }
        let event = &model.symbol_type_events[*index];
        if !event.changed
            && let Some(role) = roles.get_mut(range.start)
            && *role == TokenRole::Candidate
        {
            let token = &model.expanded_tokens[range.start];
            if token.kind == TokenKind::Ident && token.text(&model.source) == model.name(event.name)
            {
                *role = TokenRole::Declaration;
            }
        }
    }
    let callbacks = crate::engine::analysis::named_callbacks::collect(model);
    for (index, statement) in model.dotted_statements.iter().enumerate() {
        if !callbacks.dotted.contains(&index) {
            set_role(&mut roles, &statement.active_tokens, TokenRole::Excluded);
        }
    }
    for slot in &model.named_slots {
        if let Some(role) = roles.get_mut(slot.order) {
            *role = TokenRole::Excluded;
        }
    }
    if model.semi_structural_commands.is_empty() {
        return roles;
    }
    let commands = crate::engine::diagnostics::check_d_pac::named_callbacks(model);
    for command in &model.semi_structural_commands {
        for option in &command.options {
            if !matches!(
                option.value,
                crate::engine::language::model::SemiStructuralValue::Symbol { .. }
            ) {
                continue;
            }
            let ordinary = command.kind
                == crate::engine::language::model::SemiStructuralKind::VarExpectationModel
                && option.name.eq_ignore_ascii_case("variable")
                && commands.variable_lookups.contains(&command.parse_order)
                || command.kind == crate::engine::language::model::SemiStructuralKind::PacModel
                    && option.name.eq_ignore_ascii_case("discount")
                    && command.callback_completed;
            if !ordinary && let Some(role) = roles.get_mut(option.callback_order.saturating_sub(1))
            {
                *role = TokenRole::Excluded;
            }
        }
    }
    roles
}

/// A token range from the parser is a hint until both the span and
/// spelling match. Unordered expansions can have several spellings at
/// one span, and repeating an accepted occurrence is significant.
pub(super) enum SiteNames {
    Ordered(Vec<Option<Name>>),
    BySpan {
        first: HashMap<Span, Name>,
        alternatives: HashSet<(Name, Span)>,
    },
}

fn expected_sites(model: &Model) -> usize {
    model.model_expression_uses.len() + model.symbol_type_events.len() + model.write_targets.len()
}

impl SiteNames {
    /// Count distinct ordered sites as their proofs arrive. The sparse
    /// fallback may expand one written span into multiple executions.
    pub(super) fn collect(view: &SemanticModel, roles: &[TokenRole]) -> (Self, usize) {
        let model = &view.model;
        let tokens = &model.expanded_tokens;
        let expected = expected_sites(model);
        // Keep a short-lived dense table only for models with frequent
        // named sites. Sparse expressions and very large files stay sparse.
        if view.unique_starts && tokens.len() <= expected.saturating_mul(8).clamp(64, 1 << 20) {
            let mut names = vec![None; roles.len()];
            let mut count = 0;
            visit_ordered_sites(model, &mut |name, span, order| {
                let order = order
                    .filter(|&i| tokens.get(i).is_some_and(|t| t.span == span))
                    .unwrap_or_else(|| tokens.partition_point(|t| t.span.start < span.start));
                if order < roles.len()
                    && roles[order] != TokenRole::Excluded
                    && let Some(token) = tokens.get(order)
                    && token.kind == TokenKind::Ident
                    && token.span == span
                    && token.text(&model.source) == model.name(name)
                {
                    count += usize::from(names[order].replace(name).is_none());
                }
            });
            return (Self::Ordered(names), count);
        }

        let mut first = HashMap::with_capacity(expected.min(65536));
        let mut alternatives = HashSet::new();
        visit_binding_sites(model, &mut |name, span| {
            #[cfg(test)]
            HASHED_SITES.update(|n| n + 1);
            if *first.entry(span).or_insert(name) != name {
                alternatives.insert((name, span));
            }
        });
        (
            Self::BySpan {
                first,
                alternatives,
            },
            expected.min(roles.len()).min(65_536),
        )
    }

    pub(super) fn name(&self, model: &Model, order: usize) -> Option<Name> {
        match self {
            Self::Ordered(names) => names[order],
            Self::BySpan {
                first,
                alternatives,
            } => {
                let token = &model.expanded_tokens[order];
                let name = *first.get(&token.span)?;
                let spelling = token.text(&model.source);
                if model.name(name) == spelling {
                    return Some(name);
                }
                if alternatives.is_empty() {
                    return None;
                }
                #[cfg(test)]
                SITE_NAME_LOOKUPS.update(|n| n + 1);
                let other = model.intern.lookup(spelling)?;
                alternatives.contains(&(other, token.span)).then_some(other)
            }
        }
    }
}

/// Parser-owned name slots. An equal spelling in a file/function/label slot
/// is not evidence that the token refers to the selected ordinary symbol.
pub(super) fn visit_binding_sites(model: &Model, add: &mut dyn FnMut(Name, Span)) {
    visit_ordered_sites(model, &mut |name, span, _| add(name, span));
}

fn visit_ordered_sites(model: &Model, visit: &mut dyn FnMut(Name, Span, Option<usize>)) {
    use crate::engine::language::model::{
        DottedHead, PathTarget, SemiStructuralKind, SemiStructuralValue, ShockKind,
    };
    for (index, event) in model.symbol_type_events.iter().enumerate() {
        if crate::engine::control::cancelled() {
            break;
        }
        let order = model
            .type_event_occurrences
            .get(index)
            .filter(|(event, _)| *event == index)
            .map(|(_, range)| range.start);
        visit(event.name, event.span, order);
    }
    for declaration in &model.predetermined {
        if crate::engine::control::cancelled() {
            break;
        }
        visit(declaration.name, declaration.span, None);
    }
    for write in &model.write_targets {
        if crate::engine::control::cancelled() {
            break;
        }
        for order in write.token_range.clone() {
            let token = &model.expanded_tokens[order];
            if crate::engine::control::cancelled() {
                break;
            }
            if token.kind == TokenKind::Ident && token.text(&model.source) == model.name(write.name)
            {
                visit(write.name, token.span, Some(order));
            }
        }
    }
    for usage in &model.model_expression_uses {
        if crate::engine::control::cancelled() {
            break;
        }
        visit(usage.name, usage.span, Some(usage.parse_order));
    }
    for (symbol, span, _) in model
        .outside_expression_uses
        .iter()
        .chain(&model.steady_state_rhs_uses)
    {
        visit(*symbol, *span, None);
    }
    for row in &model.command_symbols {
        if crate::engine::control::cancelled() {
            break;
        }
        visit(row.name, row.span, Some(row.parse_order));
    }
    let mut add = |name, span| visit(name, span, None);
    let model_callbacks = crate::engine::diagnostics::check_d_pac::named_callbacks(model);
    for command in &model.semi_structural_commands {
        if crate::engine::control::cancelled() {
            break;
        }
        if command.kind != SemiStructuralKind::PacModel
            && !model_callbacks
                .variable_lookups
                .contains(&command.parse_order)
        {
            continue;
        }
        for option in &command.options {
            if crate::engine::control::cancelled() {
                break;
            }
            if (command.kind == SemiStructuralKind::PacModel
                && option.name.eq_ignore_ascii_case("discount")
                || command.kind == SemiStructuralKind::VarExpectationModel
                    && option.name.eq_ignore_ascii_case("variable"))
                && let SemiStructuralValue::Symbol { name: symbol, span } = &option.value
            {
                add(*symbol, *span);
            }
        }
    }
    for row in model.varobs.iter().chain(&model.varexobs) {
        if crate::engine::control::cancelled() {
            break;
        }
        add(row.name, row.span);
    }
    for row in &model.instrument_uses {
        if crate::engine::control::cancelled() {
            break;
        }
        add(row.name, row.span);
    }
    for row in &model.irf_shocks_options {
        if crate::engine::control::cancelled() {
            break;
        }
        for (symbol, span) in &row.names {
            if crate::engine::control::cancelled() {
                break;
            }
            add(*symbol, *span);
        }
    }
    for row in &model.change_type_statements {
        if crate::engine::control::cancelled() {
            break;
        }
        for (symbol, span) in &row.names {
            if crate::engine::control::cancelled() {
                break;
            }
            add(*symbol, *span);
        }
    }
    for row in &model.var_removed {
        if crate::engine::control::cancelled() {
            break;
        }
        add(row.name, row.name_span);
    }
    for row in model
        .estimated_params
        .iter()
        .chain(&model.estimated_params_init)
        .chain(&model.estimated_params_bounds)
        .chain(&model.estimated_params_remove)
    {
        add(row.name, row.name_span);
        if let (Some(symbol), Some(span)) = (row.corr_with, row.corr_with_span) {
            add(symbol, span);
        }
    }
    for (symbol, span) in &model.observation_trends {
        if crate::engine::control::cancelled() {
            break;
        }
        add(*symbol, *span);
    }
    for block in &model.deterministic_trends {
        for row in &block.rows {
            add(row.name, row.name_span);
        }
    }
    for block in &model.conditional_forecast_paths {
        for row in &block.rows {
            if row.parse_order.is_some()
                && row.value_expressions.iter().all(|value| value.completed)
            {
                add(row.name, row.name_span);
            }
        }
    }
    for block in &model.moment_calibration {
        for row in &block.rows {
            add(row.first, row.first_span);
            add(row.second, row.second_span);
        }
    }
    for block in &model.irf_calibration {
        for row in &block.rows {
            add(row.endogenous, row.endogenous_span);
            add(row.exogenous, row.exogenous_span);
        }
    }
    for row in &model.optim_weights {
        if crate::engine::control::cancelled() {
            break;
        }
        add(row.first, row.first_span);
        if let (Some(symbol), Some(span)) = (row.second, row.second_span) {
            add(symbol, span);
        }
    }
    for row in &model.init2shocks_blocks {
        if crate::engine::control::cancelled() {
            break;
        }
        for target in &row.rows {
            if crate::engine::control::cancelled() {
                break;
            }
            add(target.endo, target.endo_span);
            add(target.exo, target.exo_span);
        }
    }
    for row in &model.shock_groups {
        if crate::engine::control::cancelled() {
            break;
        }
        for (symbol, span) in &row.members {
            if crate::engine::control::cancelled() {
                break;
            }
            add(*symbol, *span);
        }
    }
    for row in &model.generate_irfs {
        if crate::engine::control::cancelled() {
            break;
        }
        for (symbol, span) in &row.exos {
            if crate::engine::control::cancelled() {
                break;
            }
            add(*symbol, *span);
        }
    }
    for row in &model.shock_blocks {
        if crate::engine::control::cancelled() {
            break;
        }
        for target in &row.scheduled {
            if crate::engine::control::cancelled() {
                break;
            }
            add(target.name, target.name_span);
        }
        for target in &row.stochastic {
            if crate::engine::control::cancelled() {
                break;
            }
            let symbols = match &target.kind {
                ShockKind::Var(symbol) | ShockKind::Stderr(symbol) => vec![*symbol],
                ShockKind::Cov(symbols) | ShockKind::Skew(symbols) => symbols.clone(),
                ShockKind::Corr { a, b } => vec![*a, *b],
            };
            for token in model.expanded_tokens[target.parse_order..]
                .iter()
                .take_while(|token| !matches!(token.kind, TokenKind::Eq | TokenKind::Semi))
            {
                if token.kind == TokenKind::Ident
                    && let Some(symbol) = symbols
                        .iter()
                        .copied()
                        .find(|symbol| model.name(*symbol) == token.text(&model.source))
                {
                    add(symbol, token.span);
                }
            }
        }
    }
    for row in model.shock_paths.iter().chain(&model.controlled_paths) {
        if crate::engine::control::cancelled() {
            break;
        }
        for stanza in &row.stanzas {
            if crate::engine::control::cancelled() {
                break;
            }
            match stanza.target {
                PathTarget::Exogenous { name: symbol, span } => add(symbol, span),
                PathTarget::Controlled {
                    exogenize,
                    exogenize_span,
                    endogenize,
                    endogenize_span,
                } => {
                    add(exogenize, exogenize_span);
                    add(endogenize, endogenize_span);
                }
            }
            for value in &stanza.values {
                if crate::engine::control::cancelled() {
                    break;
                }
                for reference in &value.path_refs {
                    if crate::engine::control::cancelled() {
                        break;
                    }
                    if model
                        .symbol_kind_in_context(reference.name, reference.symbol_type_context)
                        .is_some()
                    {
                        add(reference.name, reference.ident_span);
                    }
                }
            }
        }
    }
    // These names are the first token of the executed row. A written
    // start can be shared by several macro executions, so use the
    // parser's token range rather than rebuilding an offset index.
    let homotopy = model
        .fact_receipts
        .get("homotopy_callback")
        .into_iter()
        .flatten()
        .zip(&model.homotopy_rows)
        .filter_map(|(receipt, row)| Some((row.name, receipt.claims.first()?.start)));
    for (name, first) in homotopy.chain(
        model
            .osr_params_bounds
            .iter()
            .map(|row| (row.name, row.active_tokens.start)),
    ) {
        if crate::engine::control::cancelled() {
            break;
        }
        if let Some(token) = model.expanded_tokens.get(first)
            && token.kind == TokenKind::Ident
            && token.text(&model.source) == model.name(name)
        {
            add(name, token.span);
        }
    }
    let callbacks = crate::engine::analysis::named_callbacks::collect(model);
    for (_, row) in model
        .dotted_statements
        .iter()
        .enumerate()
        .filter(|(index, _)| callbacks.dotted.contains(index))
    {
        if crate::engine::control::cancelled() {
            break;
        }
        let target_start = model
            .expanded_tokens
            .get(row.active_tokens.start)
            .map(|token| token.span);
        // Both heads are read from this exact accepted parser execution.
        let source_start = model
            .expanded_tokens
            .get(row.active_tokens.clone())
            .and_then(|tokens| {
                tokens
                    .iter()
                    .position(|token| token.kind == TokenKind::Eq)
                    .and_then(|index| tokens.get(index + 1))
            })
            .map(|token| token.span);
        for (head, start) in std::iter::once((&row.head, target_start))
            .chain(row.copy_source.as_ref().map(|head| (head, source_start)))
        {
            match head {
                DottedHead::Param { first, .. } => {
                    if let Some(span) = start {
                        add(*first, span);
                    }
                }
                DottedHead::Std {
                    first, first_span, ..
                } => add(*first, *first_span),
                DottedHead::Corr {
                    first,
                    first_span,
                    second,
                    second_span,
                    ..
                } => {
                    add(*first, *first_span);
                    add(*second, *second_span);
                }
                DottedHead::Vec { names } => {
                    for (symbol, span) in names {
                        if crate::engine::control::cancelled() {
                            break;
                        }
                        add(*symbol, *span);
                    }
                }
            }
        }
    }
}

pub(super) struct Decision {
    pub declaration: (String, Span),
    pub kind: &'static str,
    pub targets: Vec<(String, Span)>,
}

pub(super) fn decision(
    view: &SemanticModel,
    name: &str,
    replacement: &str,
) -> Result<Decision, Refusal> {
    check_cancelled()?;
    if !view.complete {
        return Err(INCOMPLETE);
    }
    let model = &view.model;
    let tags = &view.tags;
    let (declaration, kind) = declaration(view, name)?;
    let event = model
        .symbol_type_events
        .iter()
        .find(|event| model.name(event.name) == name);
    // A retype through a model-local binding requires that binding's guards.
    if kind == "external_function"
        || event.is_some_and(|event| event.kind.as_str() == "external_function")
    {
        return Err(Refusal::new(
            "EXTERNAL_IMPLEMENTATION",
            "An external function name also identifies its MATLAB implementation. Rename cannot update that implementation and its callers outside this model; no edits were proposed.",
        ));
    }
    if kind == "database_variable" {
        return Err(Refusal::new(
            "EXTERNAL_DATABASE_MEMBER",
            "This name identifies a member of an external database. Rename cannot update that database's fields; no edits were proposed.",
        ));
    }
    if !is_legal_ident(name) || !is_legal_ident(replacement) {
        return Err(IDENTIFIER);
    }
    if !renameable(kind) || event.is_some_and(|event| !renameable(event.kind.as_str())) {
        return Err(BINDING);
    }
    if model
        .shock_paths
        .iter()
        .chain(&model.controlled_paths)
        .flat_map(|block| &block.stanzas)
        .flat_map(|stanza| &stanza.values)
        .filter(|value| value.completed)
        .flat_map(|value| &value.path_refs)
        .any(|reference| {
            !reference.call
                && model.name(reference.name) == name
                && reference.namespace.as_ref().is_some_and(|namespace| {
                    !matches!(
                        namespace.as_str(),
                        "init" | "initval" | "self" | "prev" | "learnt_in"
                    ) && model.databases.iter().any(|database| {
                        database
                            .names
                            .iter()
                            .any(|(database, _)| model.name(*database) == namespace)
                    })
                })
        })
    {
        return Err(Refusal::new(
            "EXTERNAL_DATABASE_MEMBER",
            "This symbol is also used as an explicit field of an external database. Rename cannot update that database's column; no edits were proposed.",
        ));
    }
    if name != replacement
        && model
            .symbol_type_events
            .iter()
            .any(|event| model.name(event.name) == replacement)
        || name != replacement
            && tags
                .iter()
                .any(|tag| tag.declaration && tag.name == replacement)
    {
        return Err(COLLISION);
    }
    let selected = model.intern.lookup(name);
    let replacement_name = model.intern.lookup(replacement);
    let mut binding_sites = HashSet::new();
    let mut capture = false;
    visit_binding_sites(model, &mut |symbol, span| {
        if Some(symbol) == selected {
            binding_sites.insert(span);
        } else if Some(symbol) == replacement_name {
            capture = true;
        }
    });
    check_cancelled()?;
    if capture {
        return Err(BINDING_CAPTURE);
    }
    let mut targets = Vec::new();
    let mut target_set = HashSet::new();
    let mut mappings = HashMap::new();
    let roles = token_roles(model);
    let mut eligible = vec![false; model.expanded_tokens.len()];
    for statement in &model.statements {
        if crate::engine::control::cancelled() {
            break;
        }
        if statement.native {
            continue;
        }
        let mut depth = 0usize;
        for order in statement.token_range.clone() {
            if crate::engine::control::cancelled() {
                break;
            }
            let token = model.expanded_tokens.get(order).ok_or(MAPPING)?;
            eligible[order] = !(depth > 0
                && model
                    .expanded_tokens
                    .get(order + 1)
                    .is_some_and(|next| next.kind == TokenKind::Eq)
                || order > 0 && model.expanded_tokens[order - 1].kind == TokenKind::Dot);
            match token.kind {
                TokenKind::LParen | TokenKind::LBrack => depth += 1,
                TokenKind::RParen | TokenKind::RBrack => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    let mut renamed_tokens = model.expanded_tokens.clone();
    for (order, token) in model.expanded_tokens.iter().enumerate() {
        if crate::engine::control::cancelled() {
            break;
        }
        if token.kind != TokenKind::Ident || token.text(&model.source) != name {
            continue;
        }
        if roles[order] == TokenRole::Excluded {
            continue;
        }
        if !binding_sites.contains(&token.span)
            && view.named.iter().any(|fact| {
                fact.declarations
                    .iter()
                    .chain(&fact.uses)
                    .any(|site| site.order == order)
            })
        {
            continue;
        }
        // Native MATLAB text has no Dynare binding. It is not a rename target.
        if !eligible[order] && !binding_sites.contains(&token.span) {
            continue;
        }
        if !binding_sites.contains(&token.span) {
            // The parser did not establish an ordinary binding at this slot.
            // Withhold the operation instead of guessing or returning a
            // partial set of known uses.
            return Err(BINDING);
        }
        let target = mappings
            .entry(token.span)
            .or_insert_with(|| view.written(token.span))
            .clone()
            .ok_or(MAPPING)?;
        view.literal_identifier(&target, name)?;
        if target_set.insert(target.clone()) {
            targets.push(target);
        }
        renamed_tokens[order].lexeme = Some(replacement.to_string());
    }
    for tag in tags.iter().filter(|tag| tag.name == name) {
        if crate::engine::control::cancelled() {
            break;
        }
        let target = tag.written.clone().ok_or(MAPPING)?;
        if target_set.insert(target.clone()) {
            targets.push(target);
        }
    }
    tags::rewrite(model, &mut renamed_tokens, tags, name, replacement).ok_or(MAPPING)?;
    if !target_set.contains(&declaration) {
        return Err(MAPPING);
    }
    // A literal macro site may execute as a different name or as native text
    // in another copy. Changing it would change a binding outside this edit.
    for (order, token) in model.expanded_tokens.iter().enumerate() {
        if crate::engine::control::cancelled() {
            break;
        }
        let Some(target) = mappings
            .entry(token.span)
            .or_insert_with(|| view.written(token.span))
            .as_ref()
        else {
            continue;
        };
        if target_set.contains(target)
            && !tags
                .iter()
                .any(|tag| tag.order == Some(order) && tag.written.as_ref() == Some(target))
            && (token.kind != TokenKind::Ident
                || token.text(&model.source) != name
                || renamed_tokens[order].text(&model.source) != replacement
                || roles[order] == TokenRole::Excluded
                || !binding_sites.contains(&token.span))
        {
            return Err(BINDING);
        }
    }
    if name != replacement {
        check_cancelled()?;
        let renamed = crate::engine::language::parser::parse_expanded_context_controlled(
            &model.source,
            renamed_tokens,
            None,
            model.macro_work_limit,
            model.analysis_context.clone(),
            model.macro_discarded.clone(),
        );
        check_cancelled()?;
        if !crate::engine::workspace::model_map::parser_complete(&renamed)
            || model.statements.len() != renamed.statements.len()
            || model
                .statements
                .iter()
                .zip(&renamed.statements)
                .any(|(before, after)| {
                    before.kind != after.kind
                        || before.native != after.native
                        || before.token_range != after.token_range
                })
            || model.symbol_type_events.len() != renamed.symbol_type_events.len()
            || model
                .symbol_type_events
                .iter()
                .zip(&renamed.symbol_type_events)
                .any(|(before, after)| {
                    let expected = if model.name(before.name) == name {
                        replacement
                    } else {
                        model.name(before.name)
                    };
                    renamed.name(after.name) != expected
                        || before.kind != after.kind
                        || before.changed != after.changed
                })
        {
            return Err(BINDING);
        }
    }
    check_cancelled()?;
    Ok(Decision {
        declaration,
        kind,
        targets,
    })
}

pub(super) fn declaration(
    view: &SemanticModel,
    name: &str,
) -> Result<((String, Span), &'static str), Refusal> {
    view.ordinary_declarations()
        .ok_or(CANCELLED)?
        .declaration(view, name)
}

#[derive(Debug)]
struct Events {
    first: usize,
    last: usize,
    accepted: Option<usize>,
}

/// One snapshot's declaration lookup and accepted final kinds. Event order,
/// rather than source position, distinguishes repeated macro executions.
#[derive(Debug)]
pub(super) struct DeclarationFacts {
    events: HashMap<Name, Events>,
    // First accepted event fixes inventory order. Later accepted type
    // changes update that entry without moving it.
    pub(super) accepted: Vec<(Name, SymbolKind)>,
    pub(super) has_external: bool,
    orders: Vec<Option<usize>>,
    tags: HashMap<String, (usize, usize)>,
    dimensions: HashMap<Name, Option<Name>>,
}

#[cfg(test)]
thread_local! {
    pub(super) static DECLARATION_EVENT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl DeclarationFacts {
    pub(super) fn collect(view: &SemanticModel) -> Self {
        let mut events = HashMap::<Name, Events>::new();
        let mut accepted = Vec::new();
        let mut has_external = false;
        for (index, event) in view.model.symbol_type_events.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            #[cfg(test)]
            DECLARATION_EVENT_VISITS.with(|count| count.set(count.get() + 1));
            let facts = events.entry(event.name).or_insert(Events {
                first: index,
                last: index,
                accepted: None,
            });
            facts.last = index;
            if view.accepted_events.contains(&index) {
                has_external |= event.kind == SymbolKind::ExternalFunction;
                if let Some(slot) = facts.accepted {
                    accepted[slot] = (event.name, event.kind);
                } else {
                    facts.accepted = Some(accepted.len());
                    accepted.push((event.name, event.kind));
                }
            }
        }
        let mut orders = vec![None; view.model.symbol_type_events.len()];
        for (event, range) in &view.model.type_event_occurrences {
            if crate::engine::control::cancelled() {
                break;
            }
            if let Some(order) = orders.get_mut(*event) {
                order.get_or_insert(range.end);
            }
        }
        let mut tags = HashMap::<String, (usize, usize)>::new();
        for (index, tag) in view.tags.iter().enumerate() {
            if crate::engine::control::cancelled() {
                break;
            }
            if tag.declaration {
                let entry = tags
                    .entry(tag.name.clone())
                    .or_insert((index, tag.declaration_order));
                entry.1 = entry.1.max(tag.declaration_order);
            }
        }
        let mut dimensions = HashMap::new();
        for row in &view.model.written_declarations {
            if crate::engine::control::cancelled() {
                break;
            }
            dimensions
                .entry(row.declaration.name)
                .or_insert_with(|| row.declaration.heterogeneity.map(|(name, _)| name));
        }
        Self {
            events,
            accepted,
            has_external,
            orders,
            tags,
            dimensions,
        }
    }

    pub(super) fn accepted_index(&self, name: Name) -> Option<usize> {
        self.events.get(&name)?.accepted
    }

    pub(super) fn accepted_kind(&self, name: Name) -> Option<SymbolKind> {
        Some(self.accepted[self.accepted_index(name)?].1)
    }

    pub(super) fn dimension(&self, name: Name) -> Option<Name> {
        self.dimensions.get(&name).copied().flatten()
    }

    pub(super) fn declaration(
        &self,
        view: &SemanticModel,
        name: &str,
    ) -> Result<((String, Span), &'static str), Refusal> {
        let events = view
            .model
            .intern
            .lookup(name)
            .and_then(|name| self.events.get(&name));
        let first =
            events.map(|events| (events.first, &view.model.symbol_type_events[events.first]));
        let tag = self.tags.get(name).map(|(first, _)| &view.tags[*first]);
        let declaration = match (first, tag) {
            (Some((index, _)), Some(tag))
                if tag.declaration_order < self.orders[index].ok_or(MAPPING)? =>
            {
                tag.written.clone().ok_or(MAPPING)?
            }
            (Some((_, event)), _) => view
                .written(if event.kind.as_str() == "external_function" {
                    view.external_name_span(event.span)
                } else {
                    event.span
                })
                .ok_or(MAPPING)?,
            (None, Some(tag)) => tag.written.clone().ok_or(MAPPING)?,
            (None, None) => return Err(BINDING),
        };
        let latest_tag = self.tags.get(name).map(|(_, order)| *order);
        let kind = match events {
            Some(events)
                if latest_tag
                    .is_none_or(|order| self.orders[events.last].is_some_and(|at| at > order)) =>
            {
                view.model.symbol_type_events[events.last].kind.as_str()
            }
            _ if latest_tag.is_some() => "var",
            _ => return Err(BINDING),
        };
        Ok((declaration, kind))
    }
}
