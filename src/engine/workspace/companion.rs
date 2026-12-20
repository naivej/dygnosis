//! Companion file mentions harvested from a root `.mod` (path resolve only).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::engine::language::command_skip::{command_statements, is_parse_skip_command};
use crate::engine::language::expr::{ExprId, ExprKind};
use crate::engine::language::lexer::{Token, TokenKind};
use crate::engine::language::macro_expand::companion_tokens;
use crate::engine::language::model::Model;
use crate::engine::language::span::Span;
use crate::engine::workspace::include_resolver::{
    normalize_separators, path_key, supplied_path_key,
};

const RANK_OPTION: u8 = 3;
const RANK_CONVENTION: u8 = 2;
const RANK_LEFTOVER: u8 = 1;

const DATAFILE_SUFFIXES: &[&str] = &[".m", ".mat", ".csv", ".xls", ".xlsx"];
const M_SUFFIXES: &[&str] = &[".m"];

#[derive(Clone, Copy)]
pub(crate) enum CompanionIdentity {
    Supplied,
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CompanionKind {
    SteadyStateFile,
    PriorRestrictions,
    Datafile,
    ModeFile,
    IrfMatchingFile,
    HelperM,
    RunScript,
}

impl CompanionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SteadyStateFile => "steady_state_file",
            Self::PriorRestrictions => "prior_restrictions",
            Self::Datafile => "datafile",
            Self::ModeFile => "mode_file",
            Self::IrfMatchingFile => "irf_matching_file",
            Self::HelperM => "helper_m",
            Self::RunScript => "run_script",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionRecord {
    pub kind: CompanionKind,
    pub named_in: Span,
    pub name: String,
    pub path: Option<PathBuf>,
}

struct Pending {
    kind: CompanionKind,
    named_in: Span,
    name: String,
    path: Option<PathBuf>,
    rank: u8,
}

pub(crate) fn extra_suffixes(kind: CompanionKind) -> &'static [&'static str] {
    match kind {
        CompanionKind::Datafile => DATAFILE_SUFFIXES,
        CompanionKind::HelperM | CompanionKind::ModeFile | CompanionKind::IrfMatchingFile => {
            M_SUFFIXES
        }
        CompanionKind::SteadyStateFile
        | CompanionKind::PriorRestrictions
        | CompanionKind::RunScript => &[],
    }
}

pub(crate) fn first_line_span(src: &str) -> Span {
    Span::new(0, src.find('\n').unwrap_or(src.len()))
}

// These sites depend only on the immutable parsed source. A successful or
// missing file lookup always belongs to the current workspace and request.
#[derive(Debug, Default)]
pub(crate) struct CompanionSites {
    mentions: Vec<Mention>,
    steady: Option<Span>,
    prior: Option<Span>,
}

#[derive(Debug)]
struct Mention {
    kind: CompanionKind,
    named_in: Span,
    name: String,
    lookup: Lookup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Lookup {
    Option { literal_path: bool },
    Quoted,
    Call,
}

#[cfg(test)]
thread_local! {
    pub(crate) static SITE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn sites(
    source: &str,
    model: &Model,
    completed: Option<&[Token]>,
) -> std::sync::Arc<CompanionSites> {
    model.companion_sites.get_or_compute(|| {
        let fresh;
        let tokens = if let Some(tokens) = completed {
            tokens
        } else {
            fresh = companion_tokens(source, model.macro_source.as_deref());
            &fresh
        };
        collect_sites(source, model, tokens)
    })
}

fn collect_sites(source: &str, model: &Model, tokens: &[Token]) -> CompanionSites {
    #[cfg(test)]
    SITE_SCANS.set(SITE_SCANS.get() + 1);
    let commands = command_statements(tokens, source);
    let mut sites = CompanionSites::default();
    let mut option_values = HashSet::new();
    for range in &commands {
        if crate::engine::control::cancelled() {
            return Default::default();
        }
        harvest_command_options(
            source,
            &tokens[range.clone()],
            range.start,
            &mut sites,
            &mut option_values,
        );
    }
    harvest_leftover_quotes(source, tokens, &option_values, &mut sites.mentions);
    harvest_ident_helpers(source, model, tokens, &commands, &mut sites.mentions);
    sites
}

pub(crate) fn harvest(
    source: &str,
    sites: &CompanionSites,
    convention: &[(CompanionKind, String)],
    identity: CompanionIdentity,
    mut resolve: impl FnMut(&str, &[&str]) -> Option<PathBuf>,
) -> Vec<CompanionRecord> {
    let mut pending = Vec::new();
    let mut attempted = HashSet::new();
    for site in &sites.mentions {
        if crate::engine::control::cancelled() {
            return Vec::new();
        }
        // The root and search paths are fixed for this harvest. Equal
        // requests have equal rank, so merge would keep the first anchor.
        // A quoted path and a qualified helper can resolve differently.
        if !attempted.insert((site.name.as_str(), site.kind, site.lookup)) {
            continue;
        }
        let (path, rank) = match site.lookup {
            Lookup::Option { literal_path } => {
                let path = if site.kind == CompanionKind::HelperM {
                    resolve_helper(&site.name, literal_path, &mut resolve)
                } else {
                    resolve(&site.name, extra_suffixes(site.kind))
                };
                (path, RANK_OPTION)
            }
            Lookup::Quoted => (resolve(&site.name, &[]), RANK_LEFTOVER),
            Lookup::Call => {
                let Some(path) = resolve_helper(&site.name, false, &mut resolve) else {
                    continue;
                };
                (Some(path), RANK_LEFTOVER)
            }
        };
        pending.push(Pending {
            kind: site.kind,
            named_in: site.named_in,
            name: site.name.clone(),
            path,
            rank,
        });
    }
    for (kind, name) in convention {
        if let Some(path) = resolve(name, extra_suffixes(*kind)) {
            let anchor = match kind {
                CompanionKind::SteadyStateFile => sites.steady,
                CompanionKind::PriorRestrictions => sites.prior,
                _ => None,
            };
            pending.push(Pending {
                kind: *kind,
                named_in: anchor.unwrap_or_else(|| first_line_span(source)),
                name: name.clone(),
                path: Some(path),
                rank: RANK_CONVENTION,
            });
        }
    }
    merge(pending, identity)
}
fn harvest_command_options(
    source: &str,
    tokens: &[Token],
    first: usize,
    sites: &mut CompanionSites,
    option_values: &mut HashSet<usize>,
) {
    // The caller supplies one complete command, beginning with the head.
    let command = tokens[0].text(source);
    if command.eq_ignore_ascii_case("steady") {
        sites.steady.get_or_insert(tokens[0].span);
    } else if command.eq_ignore_ascii_case("estimation")
        || command.eq_ignore_ascii_case("method_of_moments")
    {
        sites.prior.get_or_insert(tokens[0].span);
    }
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < tokens.len() {
        if crate::engine::control::cancelled() {
            return;
        }
        match tokens[i].kind {
            TokenKind::LParen => {
                depth += 1;
                i += 1;
                continue;
            }
            TokenKind::RParen => {
                depth -= 1;
                i += 1;
                continue;
            }
            TokenKind::Ident if depth == 1 => {
                let next_kind = tokens.get(i + 1).map(|next| next.kind);
                if next_kind != Some(TokenKind::Eq) {
                    i += 1;
                    continue;
                }
                let option = tokens[i].text(source);
                let val_i = i + 2;
                let Some(val) = tokens.get(val_i) else {
                    i += 1;
                    continue;
                };
                if let Some(kind) = option_kind(command, option) {
                    let value = if command.eq_ignore_ascii_case("external_function")
                        && val.kind == TokenKind::Ident
                    {
                        let (name, named_in, end) = qualified_name(source, tokens, val_i);
                        i += end - val_i;
                        Some((name, named_in))
                    } else {
                        option_value(source, val, kind)
                    };
                    if let Some((name, named_in)) = value {
                        option_values.insert(first + val_i);
                        let literal_path = val.kind == TokenKind::String
                            && name
                                .rsplit_once('.')
                                .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("m"));
                        sites.mentions.push(Mention {
                            kind,
                            named_in,
                            name,
                            lookup: Lookup::Option { literal_path },
                        });
                    }
                }
                i += 3;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
}

/// The full written function name, including namespace components and trivia.
fn qualified_name(source: &str, tokens: &[Token], start: usize) -> (String, Span, usize) {
    let mut name = tokens[start].text(source).to_string();
    let mut end = start;
    while tokens
        .get(end + 1)
        .is_some_and(|t| t.kind == TokenKind::Dot)
        && tokens
            .get(end + 2)
            .is_some_and(|t| t.kind == TokenKind::Ident)
    {
        name.push('.');
        name.push_str(tokens[end + 2].text(source));
        end += 2;
    }
    (
        name,
        Span::new(
            tokens[start].span.start as usize,
            tokens[end].span.end as usize,
        ),
        end,
    )
}

/// Package function identities resolve relative to their package's parent.
/// Explicit quoted `.m` paths retain the collector's existing file semantics.
fn resolve_helper(
    name: &str,
    literal_path: bool,
    resolve: &mut impl FnMut(&str, &[&str]) -> Option<PathBuf>,
) -> Option<PathBuf> {
    if !literal_path && name.contains('.') {
        let parts: Vec<_> = name.split('.').collect();
        if parts.iter().all(|part| {
            let mut bytes = part.bytes();
            bytes
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
                && bytes.all(|c| c.is_ascii_alphanumeric() || c == b'_')
        }) {
            let mut path = parts[..parts.len() - 1]
                .iter()
                .map(|part| format!("+{part}/"))
                .collect::<String>();
            path.push_str(parts.last().unwrap());
            path.push_str(".m");
            return resolve(&path, &[]);
        }
    }
    resolve(name, extra_suffixes(CompanionKind::HelperM))
}

fn option_kind(command: &str, option: &str) -> Option<CompanionKind> {
    let cmd = command.to_ascii_lowercase();
    let opt = option.to_ascii_lowercase();
    match opt.as_str() {
        "datafile" => Some(CompanionKind::Datafile),
        "file" if cmd == "data" => Some(CompanionKind::Datafile),
        "filename" if cmd == "initval_file" || cmd == "histval_file" => {
            Some(CompanionKind::Datafile)
        }
        "mode_file" => Some(CompanionKind::ModeFile),
        "irf_matching_file" => Some(CompanionKind::IrfMatchingFile),
        "gsa_sample_file" => Some(CompanionKind::Datafile),
        "function" if cmd == "prior_function" || cmd == "posterior_function" => {
            Some(CompanionKind::HelperM)
        }
        "name" | "first_deriv_provided" | "second_deriv_provided" if cmd == "external_function" => {
            Some(CompanionKind::HelperM)
        }
        _ => None,
    }
}

fn option_value(source: &str, val: &Token, kind: CompanionKind) -> Option<(String, Span)> {
    match val.kind {
        TokenKind::String => {
            let raw = val.text(source);
            let name = strip_quotes(raw).to_string();
            if name.is_empty() {
                return None;
            }
            Some((name, val.span))
        }
        TokenKind::Ident => {
            let name = val.text(source);
            if kind == CompanionKind::Datafile && matches!(name, "0" | "1") {
                return None;
            }
            if name.is_empty() {
                return None;
            }
            Some((name.to_string(), val.span))
        }
        TokenKind::Number => {
            let name = val.text(source);
            if kind == CompanionKind::Datafile && matches!(name, "0" | "1") {
                return None;
            }
            None
        }
        _ => None,
    }
}

fn harvest_leftover_quotes(
    source: &str,
    tokens: &[Token],
    option_values: &HashSet<usize>,
    mentions: &mut Vec<Mention>,
) {
    for (index, tok) in tokens.iter().enumerate() {
        if crate::engine::control::cancelled() {
            return;
        }
        if tok.kind != TokenKind::String {
            continue;
        }
        if option_values.contains(&index) {
            continue;
        }
        let name = strip_quotes(tok.text(source)).to_string();
        let Some(kind) = leftover_kind(&name) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        mentions.push(Mention {
            kind,
            named_in: tok.span,
            name,
            lookup: Lookup::Quoted,
        });
    }
}
fn leftover_kind(name: &str) -> Option<CompanionKind> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".m") {
        Some(CompanionKind::HelperM)
    } else if lower.ends_with(".mat")
        || lower.ends_with(".csv")
        || lower.ends_with(".xls")
        || lower.ends_with(".xlsx")
    {
        Some(CompanionKind::Datafile)
    } else {
        None
    }
}

fn harvest_ident_helpers(
    source: &str,
    model: &Model,
    tokens: &[Token],
    commands: &[std::ops::Range<usize>],
    mentions: &mut Vec<Mention>,
) {
    // Declaration metadata has Ident(...) syntax but is not a native call.
    // Use parser token receipts, not spelling or written spans: macro copies
    // can share a span while a separate call with the same name remains real.
    let declarations: HashSet<_> = model
        .written_declarations
        .iter()
        .filter_map(|declaration| {
            let order = declaration.token_range.start;
            let original = model.expanded_token_origins.get(order)?;
            let parsed = model.expanded_tokens.get(order)?;
            let token = tokens.get(original.start)?;
            (original.len() == 1
                && token.kind == TokenKind::Ident
                && token.span == parsed.span
                && token.text(source) == model.name(declaration.declaration.name))
            .then_some(original.start)
        })
        .collect();
    let mut calls = Vec::new();
    for a in model
        .param_assignments
        .iter()
        .chain(&model.helper_assignments)
        .chain(&model.initval)
        .chain(&model.endval)
    {
        if let Some(id) = a.expr {
            collect_calls(model, id, &mut calls);
        }
    }
    for eq in &model.steady_state_equations {
        if let Some(id) = eq.lhs_expr {
            collect_calls(model, id, &mut calls);
        }
        if let Some(id) = eq.rhs_expr {
            collect_calls(model, id, &mut calls);
        }
    }
    // Equal call names have the same lookup and merge rank. Keep their
    // first anchor in discovery order, with parsed calls before token-only
    // calls. Options and quoted paths retain their own lookup rules.
    let mut seen = HashSet::new();
    let mut parsed = HashMap::new();
    for (name, named_in) in calls {
        if seen.contains(name) {
            continue;
        }
        seen.insert(name.to_owned());
        parsed.insert((named_in.start, name), mentions.len());
        mentions.push(Mention {
            kind: CompanionKind::HelperM,
            named_in,
            name: name.to_owned(),
            lookup: Lookup::Call,
        });
    }

    for i in 0..tokens.len().saturating_sub(1) {
        if crate::engine::control::cancelled() {
            return;
        }
        if tokens[i].kind != TokenKind::Ident
            || i > 0 && tokens[i - 1].kind == TokenKind::Dot
            || declarations.contains(&i)
        {
            continue;
        }
        if !matches!(tokens[i + 1].kind, TokenKind::LParen | TokenKind::Dot) {
            continue;
        }
        let (name, named_in, end) = qualified_name(source, tokens, i);
        if tokens
            .get(end + 1)
            .is_none_or(|t| t.kind != TokenKind::LParen)
        {
            continue;
        }
        if let Some(&slot) = parsed.get(&(named_in.start, name.as_str())) {
            mentions[slot].named_in = named_in;
        }
        if seen.contains(&name) {
            continue;
        }
        let ident = &tokens[i];
        if let Some(block) = model.model_block
            && span_contains(block, ident.span)
        {
            continue;
        }
        if commands
            .get(commands.partition_point(|range| range.end <= i))
            .is_some_and(|range| range.contains(&i))
        {
            continue;
        }
        if is_parse_skip_command(&name) {
            continue;
        }
        if end == i && is_timing_paren(tokens, source, end + 1) {
            continue;
        }
        if name.is_empty() {
            continue;
        }
        seen.insert(name.clone());
        mentions.push(Mention {
            kind: CompanionKind::HelperM,
            named_in,
            name,
            lookup: Lookup::Call,
        });
    }
}
fn collect_calls<'a>(model: &'a Model, id: ExprId, out: &mut Vec<(&'a str, Span)>) {
    let expr = model.exprs.get(id);
    match &expr.kind {
        ExprKind::Call { callee, args } => {
            let name = model.name(*callee);
            out.push((name, expr.span));
            for arg in args {
                collect_calls(model, *arg, out);
            }
        }
        ExprKind::Unary { arg, .. }
        | ExprKind::SteadyState { arg }
        | ExprKind::Expectation { arg, .. } => {
            collect_calls(model, *arg, out);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            collect_calls(model, *lhs, out);
            collect_calls(model, *rhs, out);
        }
        ExprKind::Ident { .. }
        | ExprKind::Number
        | ExprKind::String
        | ExprKind::Error
        | ExprKind::PathNamespace { .. } => {}
    }
}

fn is_timing_paren(tokens: &[Token], source: &str, lparen_i: usize) -> bool {
    let mut k = lparen_i + 1;
    if tokens
        .get(k)
        .is_some_and(|t| matches!(t.kind, TokenKind::Plus | TokenKind::Minus))
    {
        k += 1;
    }
    match (tokens.get(k), tokens.get(k + 1)) {
        (Some(num), Some(rp)) if num.kind == TokenKind::Number && rp.kind == TokenKind::RParen => {
            is_integer_lexeme(num.text(source))
        }
        _ => false,
    }
}

fn is_integer_lexeme(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn span_contains(outer: Span, inner: Span) -> bool {
    inner.start >= outer.start && inner.end <= outer.end
}

fn strip_quotes(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'\'' && b[b.len() - 1] == b'\'') || (b[0] == b'"' && b[b.len() - 1] == b'"'))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn merge(pending: Vec<Pending>, identity: CompanionIdentity) -> Vec<CompanionRecord> {
    let mut map: HashMap<String, Pending> = HashMap::new();
    for p in pending {
        let key = record_key(&p, identity);
        match map.get(&key) {
            Some(old) if old.rank >= p.rank => {}
            _ => {
                map.insert(key, p);
            }
        }
    }
    let mut out: Vec<CompanionRecord> = map
        .into_values()
        .map(|p| CompanionRecord {
            kind: p.kind,
            named_in: p.named_in,
            name: p.name,
            path: p.path,
        })
        .collect();
    out.sort_by(|a, b| {
        a.named_in
            .start
            .cmp(&b.named_in.start)
            .then(a.named_in.end.cmp(&b.named_in.end))
            .then(a.name.cmp(&b.name))
    });
    out
}

fn record_key(p: &Pending, identity: CompanionIdentity) -> String {
    match &p.path {
        Some(path) => format!(
            "path:{}",
            match identity {
                CompanionIdentity::Supplied => supplied_path_key(&path.to_string_lossy()),
                CompanionIdentity::Host => path_key(path),
            }
        ),
        None => {
            let n = match identity {
                CompanionIdentity::Supplied => supplied_path_key(&p.name),
                CompanionIdentity::Host => {
                    let n = normalize_separators(&p.name);
                    if cfg!(windows) {
                        n.to_ascii_lowercase()
                    } else {
                        n
                    }
                }
            };
            format!("unresolved:{n}")
        }
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::{CompanionIdentity, harvest};
    use crate::engine::language::{
        lexer::{TokenKind, tokenize},
        macro_expand::expand_macros,
        parser::parse,
    };
    use crate::engine::workspace::Workspace;
    use std::collections::BTreeMap;

    #[test]
    fn plain_model_analysis_and_companion_search_share_one_written_lexer() {
        // No input macro can change these bytes. A duplicate lex here used
        // to charge the editor for several whole scans on every edit.
        use crate::engine::language::lexer::TOKENIZED_BYTES;
        for count in [1, 7, 127] {
            for separator in ["\n", "\r\n"] {
                let source = format!(
                    "// λ{separator}parameters p;{separator}p={};{separator}",
                    vec!["helper(.5)"; count].join("+")
                );
                TOKENIZED_BYTES.set(0);
                let model = parse(&source);
                // The assignment parser can separately check the RHS.
                let after_parse = TOKENIZED_BYTES.get();
                assert!(after_parse < source.len() * 2);
                let written = model.written_tokens();
                let sites = super::sites(&source, &model, None);
                assert!(sites.mentions.iter().any(|site| site.name == "helper"));
                assert_eq!(
                    written
                        .iter()
                        .filter(|t| t.text(&source) == "helper")
                        .count(),
                    count
                );
                assert_eq!(TOKENIZED_BYTES.get(), after_parse, "{count} calls");
            }
        }
    }

    #[test]
    fn command_options_resolve_only_their_own_execution() {
        // Loop copies can share a written span. Re-scanning that span for
        // each copy repeated every other file probe and mixed their options.
        for count in [1, 3, 41] {
            for newline in ["\n", "\r\n"] {
                let source = format!(
                    "@#for i in 1:{count}\nestimation(datafile=data@{{i}}, mode_file='fit@{{i}}.mat');\n@#endfor\n"
                ).replace('\n', newline);
                let model = parse(&source);
                let mut probes = Vec::new();
                let rows = harvest(
                    &source,
                    &super::sites(&source, &model, None),
                    &[],
                    CompanionIdentity::Supplied,
                    |name, _| {
                        probes.push(name.to_owned());
                        None
                    },
                );
                let expected = (1..=count)
                    .flat_map(|i| [format!("data{i}"), format!("fit{i}.mat")])
                    .collect::<Vec<_>>();
                assert_eq!(probes, expected, "{source:?}");
                for row in &rows {
                    let written = &source[row.named_in.start as usize..row.named_in.end as usize];
                    assert!(
                        matches!(written, "data@{i}" | "'fit@{i}.mat'"),
                        "{row:?}: {written:?}"
                    );
                }
                assert_eq!(rows.len(), expected.len());
            }
        }
    }

    #[test]
    fn repeated_options_recheck_each_distinct_lookup_once() {
        // Companion paths are selected at the root, so identical lookups
        // in a loop have the same rank and anchor choice until a new harvest.
        for count in [1, 3, 41] {
            let source = format!(
                "estimation(datafile=sample);\n@#for i in 1:{count}\nestimation(datafile=sample);\n@#endfor\n"
            );
            let model = parse(&source);
            let sites = super::sites(&source, &model, None);
            for present in [false, true, false] {
                let mut attempts = Vec::new();
                let rows = harvest(
                    &source,
                    &sites,
                    &[],
                    CompanionIdentity::Supplied,
                    |name, suffixes| {
                        attempts.push(name.to_owned());
                        assert!(suffixes.contains(&".mat"));
                        present.then(|| std::path::PathBuf::from("sample.mat"))
                    },
                );
                assert_eq!(attempts, ["sample"], "{count} copies");
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].path.is_some(), present);
                assert_eq!(
                    rows[0].named_in.start as usize,
                    source.find("sample").unwrap()
                );
            }
        }
    }

    #[test]
    fn repeated_calls_resolve_once_per_file_and_keep_the_first_anchor() {
        // The same helper can appear in both the AST and written tokens.
        // Probe it once per harvest, including misses, and refresh next time.
        for count in [1, 2, 17, 100] {
            let source = format!("parameters p; p={};", vec!["helper(.5)"; count].join("+"));
            let model = parse(&source);
            for present in [false, true, false] {
                let mut probes = Vec::new();
                let records = harvest(
                    &source,
                    &super::sites(&source, &model, None),
                    &[],
                    CompanionIdentity::Supplied,
                    |name, extra| {
                        probes.push((name.to_owned(), extra.join("")));
                        present.then(|| std::path::PathBuf::from("helper.m"))
                    },
                );
                assert_eq!(
                    probes,
                    [("helper".into(), ".m".into())],
                    "calls={count}, present={present}"
                );
                assert_eq!(records.len(), usize::from(present));
                if let Some(record) = records.first() {
                    assert_eq!(record.name, "helper");
                    assert_eq!(
                        record.named_in.start as usize,
                        source.find("helper").unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn declaration_metadata_does_not_probe_a_helper_file() {
        // Guards display metadata adding false related files and missing-file
        // inputs that every later semantic request must validate.
        for present in [false, true] {
            let mut files = BTreeMap::from([(
                "root.mod".into(),
                "var sample(long_name='Sample'); model; sample=0; end;".into(),
            )]);
            if present {
                files.insert("sample.m".into(), "function y=sample(x)\ny=x;\nend;".into());
            }
            let mut workspace = Workspace::overlay_documents(&files);
            workspace.input_revision("root.mod").unwrap();
            assert!(
                !workspace
                    .companion_records("root.mod")
                    .unwrap()
                    .iter()
                    .any(|record| record.name == "sample"),
                "metadata became a helper"
            );
            assert!(
                !workspace
                    .input_snapshots
                    .get("root.mod")
                    .expect("captured overlay inputs")
                    .keys()
                    .any(|path| matches!(
                        std::path::Path::new(path)
                            .file_name()
                            .and_then(|name| name.to_str()),
                        Some("sample" | "sample.m")
                    )),
                "metadata added lookup guards"
            );
        }
    }

    #[test]
    fn metadata_filter_keeps_a_real_helper_with_the_same_name() {
        // Guards filtering by spelling rather than a proven declaration site.
        let source =
            "var sample(long_name='Sample'); parameters p; p=sample(.5); model; sample=p; end;";
        let files = BTreeMap::from([
            ("root.mod".into(), source.into()),
            ("sample.m".into(), "function y=sample(x)\ny=x;\nend;".into()),
        ]);
        let mut workspace = Workspace::overlay_documents(&files);
        workspace.input_revision("root.mod").unwrap();
        assert!(
            workspace.input_snapshots["root.mod"].contains_key("sample.m"),
            "real helper lost its file guard"
        );
        let record = workspace
            .companion_records("root.mod")
            .unwrap()
            .iter()
            .find(|record| record.name == "sample")
            .expect("real helper call");
        assert!(record.path.is_some());
        assert_eq!(
            &source[record.named_in.start as usize..record.named_in.end as usize],
            "sample"
        );
        assert_eq!(
            record.named_in.start as usize,
            source.find("sample(.5)").unwrap()
        );
    }

    #[test]
    fn shared_written_span_keeps_native_call_after_a_declaration_copy() {
        // Guards a span-based exclusion removing a real native call when a
        // macro loop gives the same written Ident(...) two different roles.
        let source = "@#for declare in [1,0]\n@#if declare\nvar\n@#endif\nsample(long_name='Sample');\n@#endfor\nmodel; sample=0; end;\n";
        let model = parse(source);
        let tokens = expand_macros(source, tokenize(source));
        let copies: Vec<_> = tokens
            .windows(2)
            .filter(|pair| {
                pair[0].kind == TokenKind::Ident
                    && pair[0].text(source) == "sample"
                    && pair[1].kind == TokenKind::LParen
            })
            .map(|pair| pair[0].span)
            .collect();
        assert_eq!(copies.len(), 2);
        assert_eq!(copies[0], copies[1], "fixture must share the written span");
        let mut probes = Vec::new();
        let records = harvest(
            source,
            &super::sites(source, &model, None),
            &[],
            CompanionIdentity::Supplied,
            |name, _| {
                probes.push(name.to_owned());
                Some(std::path::PathBuf::from("sample.m"))
            },
        );
        assert_eq!(
            probes,
            ["sample"],
            "only the native occurrence may probe a helper"
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "sample");
    }
}
