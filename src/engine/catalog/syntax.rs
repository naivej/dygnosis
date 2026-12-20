//! Shared, source-free reference for the pinned Dynare grammar.
//!
//! Stable kind/context identifiers are strings so that transports can add filters
//! without exposing a second enum inventory. The generated records retain
//! spelling roles separately: `log` in a model and `var(log)` are not one form.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::OnceLock,
};

use serde::{Deserialize, Serialize};

use super::manual::option_description;

mod directory;
mod heading;
pub(crate) type Heading = heading::Heading<&'static str, &'static [&'static str]>;

const SYNTAX_DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/syntax.deflate"));

/// Spelling lookups borrow the build's sorted names. Open the compressed
/// documentation only when the editor actually needs headings.
pub(crate) struct EditorReference {
    names: Vec<&'static str>,
    top_level: Vec<&'static str>,
    blocks: Vec<&'static str>,
}

#[cfg(test)]
thread_local! {
    static HEADING_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn editor_reference() -> &'static EditorReference {
    static REFERENCE: OnceLock<EditorReference> = OnceLock::new();
    fn words(text: &'static str) -> Vec<&'static str> {
        text.split_terminator('\0').collect()
    }
    REFERENCE.get_or_init(|| EditorReference {
        names: words(include_str!(concat!(env!("OUT_DIR"), "/names"))),
        top_level: words(include_str!(concat!(env!("OUT_DIR"), "/top_level"))),
        blocks: words(include_str!(concat!(env!("OUT_DIR"), "/blocks"))),
    })
}

fn spelling_order(lower: &str, typed: &str) -> std::cmp::Ordering {
    lower
        .bytes()
        .cmp(typed.bytes().map(|b| b.to_ascii_lowercase()))
}

impl EditorReference {
    pub(crate) fn known(&self, name: &str) -> bool {
        self.names
            .binary_search_by(|s| spelling_order(s, name))
            .is_ok()
    }

    pub(crate) fn top_level_prefix(&self, text: &str) -> bool {
        let at = self
            .top_level
            .partition_point(|name| spelling_order(name, text).is_lt());
        self.top_level
            .get(at)
            .and_then(|name| name.get(..text.len()))
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(text))
    }

    pub(crate) fn headings(&self) -> &'static [Heading] {
        #[cfg(test)]
        HEADING_READS.update(|n| n + 1);
        // The build joins the fields in display order. Hold the text once
        // and let each heading borrow consecutive slices of that same index.
        static TEXT: OnceLock<Box<str>> = OnceLock::new();
        static WORDS: OnceLock<Box<[&str]>> = OnceLock::new();
        static HEADINGS: OnceLock<Box<[Heading]>> = OnceLock::new();
        HEADINGS.get_or_init(|| {
            let text = TEXT.get_or_init(|| {
                let bytes = miniz_oxide::inflate::decompress_to_vec(include_bytes!(concat!(
                    env!("OUT_DIR"),
                    "/headings.deflate"
                )))
                .expect("bundled syntax headings must decompress");
                String::from_utf8(bytes)
                    .expect("valid syntax headings")
                    .into_boxed_str()
            });
            let mut fields: &[&str] = WORDS.get_or_init(|| text.split_terminator('\0').collect());
            let mut headings = Vec::new();
            while !fields.is_empty() {
                let [name, kind, summary, rest @ ..] = fields else {
                    panic!("incomplete bundled syntax heading");
                };
                fields = rest;
                let mut list = || {
                    let length = fields[0].parse().expect("valid heading list size");
                    let (values, tail) = fields[1..].split_at(length);
                    fields = tail;
                    values
                };
                headings.push(Heading {
                    name,
                    kind,
                    summary,
                    parent: list().first().copied(),
                    aliases: list(),
                    contexts: list(),
                    signatures: list(),
                });
            }
            headings.into_boxed_slice()
        })
    }

    pub(crate) fn directive(&self, word: &str) -> Option<&Heading> {
        self.headings().iter().find(|row| {
            row.kind == "macro_directive"
                && heading::spellings(row.name, row.aliases, row.kind)
                    .any(|name| word.eq_ignore_ascii_case(name))
        })
    }
}

/// A documented choice is distinct from the grammar domain that accepts it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyntaxValue {
    pub value: String,
    pub token_kind: String,
    pub insert_text: String,
    pub case_sensitive: bool,
    #[serde(default)]
    pub forms: Vec<String>,
    #[serde(default)]
    pub signed: bool,
    pub description: String,
    pub status: String,
    pub applicability: String,
    pub grammar_sources: Vec<String>,
    pub manual_sources: Vec<String>,
    #[serde(default)]
    pub default: bool,
}

impl SyntaxValue {
    pub(crate) fn matches_literal(&self, text: &str) -> bool {
        if self.token_kind == "integer" && !self.signed && text.starts_with(['+', '-']) {
            return false;
        }
        let value = match self.token_kind.as_str() {
            "quoted" => {
                let quote = text.as_bytes().first().copied();
                if quote != Some(b'\'')
                    || text.len() < 2
                    || text.as_bytes().last().copied() != quote
                {
                    return false;
                }
                &text[1..text.len() - 1]
            }
            "integer"
                if !text.is_empty()
                    && text.bytes().enumerate().all(|(at, byte)| {
                        byte.is_ascii_digit() || at == 0 && matches!(byte, b'+' | b'-')
                    }) =>
            {
                text
            }
            "bare" => text,
            _ => return false,
        };
        if self.token_kind == "integer" {
            let Ok(number) = value.parse::<i64>() else {
                return false;
            };
            return self.value.parse::<i64>() == Ok(number);
        }
        if self.case_sensitive {
            value == self.value
        } else {
            value.eq_ignore_ascii_case(&self.value)
        }
    }

    pub(crate) fn help(&self) -> String {
        let mut help = if self.description.is_empty() {
            "This value is listed here. Its meaning is unavailable in the bundled reference."
                .to_owned()
        } else {
            self.description.clone()
        };
        if self.default {
            help.push_str(" Default.");
        }
        if !self.applicability.is_empty() {
            help.push_str("\n\n");
            help.push_str(&self.applicability);
        }
        help
    }
}

/// Finite grammar alternatives and documented choices in open domains.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyntaxValueDomain {
    pub kind: String,
    pub open_rules: Vec<String>,
    pub forms: Vec<String>,
    pub choices: Vec<SyntaxValue>,
    pub complete: bool,
    #[serde(default)]
    pub gaps: Vec<String>,
}

/// One written option, or an open per-symbol partition-key slot.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyntaxOption {
    pub name: String,
    pub open_slot: bool,
    pub signatures: Vec<String>,
    #[serde(default)]
    pub value_rules: Vec<String>,
    #[serde(default)]
    pub description: String,
    pub grammar_sources: Vec<String>,
    #[serde(default)]
    pub value_count: usize,
}

/// One syntax spelling in one accepted role and context.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyntaxRecord {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub contexts: Vec<String>,
    pub parent: Option<String>,
    pub signatures: Vec<String>,
    #[serde(default)]
    pub value_rules: Vec<String>,
    pub summary: String,
    pub aliases: Vec<String>,
    pub options: Vec<SyntaxOption>,
    pub grammar_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manual_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<SyntaxValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_domain: Option<SyntaxValueDomain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<SyntaxSelector>,
    /// Alternatives of jointly required conditions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applicability: Vec<Vec<SyntaxSelector>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub applicability_text: String,
}

/// A controlling option required for a documented nested choice.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SyntaxSelector {
    pub option: String,
    pub value: String,
    /// Written path of the containing pair list, or the command when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Exact name and independent narrowing filters. Search is a literal substring.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SyntaxQuery {
    pub name: Option<String>,
    pub search: Option<String>,
    pub kind: Option<String>,
    pub context: Option<String>,
    pub parent: Option<String>,
    pub option: Option<String>,
    pub slot: Option<String>,
}

/// Deterministic results before transport paging.
#[derive(Clone, Debug, Serialize)]
pub struct SyntaxQueryResult {
    pub records: Vec<SyntaxRecord>,
    /// Whether the exact name exists before applying context/parent/kind filters.
    pub known_name: bool,
    pub available_contexts: Vec<String>,
}

/// Complete finite reference inventory. It contains no source-model analysis.
pub fn records() -> &'static [SyntaxRecord] {
    let rows = catalog().all_records();
    #[cfg(test)]
    DETAIL_ROWS.update(|count| count + rows.len());
    rows
}

/// Borrowed view of one role. Neither listing nor filtering clones its strings.
struct Entry<'a> {
    name: &'a str,
    kind: &'a str,
    parent: Option<&'a str>,
    summary: &'a str,
    contexts: &'a [String],
    aliases: &'a [String],
    option: Option<&'a str>,
    slot: Option<&'a str>,
}

impl directory::Directory {
    fn len(&self) -> usize {
        self.name.len()
    }

    fn entry(&self, i: usize) -> Entry<'_> {
        let word = |id: u16| self.words[id as usize].as_str();
        Entry {
            name: word(self.name[i]),
            kind: word(self.kind[i]),
            summary: word(self.summary[i]),
            parent: self.parent[i].map(word),
            contexts: &self.lists[self.contexts[i] as usize],
            aliases: &self.lists[self.aliases[i] as usize],
            option: self.option[i].map(word),
            slot: self.slot[i].map(word),
        }
    }

    fn iter(&self) -> impl Iterator<Item = Entry<'_>> {
        (0..self.len()).map(|i| self.entry(i))
    }
}

#[derive(Default)]
struct Catalog {
    rows: directory::Directory,
    blocks: Vec<OnceLock<Vec<SyntaxRecord>>>,
    all: OnceLock<Vec<SyntaxRecord>>,
    order: Vec<Form>,
    names: HashMap<String, Vec<Form>>,
    parents: HashMap<String, Vec<Form>>,
    contexts: BTreeSet<String>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static DETAIL_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static FULL_CATALOG_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn catalog() -> &'static Catalog {
    #[cfg(test)]
    FULL_CATALOG_READS.set(FULL_CATALOG_READS.get() + 1);
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(Catalog::load)
}

impl Catalog {
    fn load() -> Self {
        let bytes = miniz_oxide::inflate::decompress_to_vec(include_bytes!(concat!(
            env!("OUT_DIR"),
            "/directory.deflate"
        )))
        .expect("bundled syntax directory must decompress");
        let rows: directory::Directory =
            serde_json::from_slice(&bytes).expect("bundled syntax directory must deserialize");
        drop(bytes);
        let mut catalog = Catalog {
            order: (0..rows.len()).map(Form).collect(),
            blocks: (1..rows.offsets.len()).map(|_| OnceLock::new()).collect(),
            rows,
            ..Default::default()
        };
        for (index, row) in catalog.rows.iter().enumerate() {
            // Index the existing reference in publication order. Aliases can
            // differ only by case, so each spelling gets this role once.
            for spelling in heading::spellings(row.name, row.aliases, row.kind) {
                let roles = catalog
                    .names
                    .entry(spelling.to_ascii_lowercase())
                    .or_default();
                if roles.last() != Some(&Form(index)) {
                    roles.push(Form(index));
                }
            }
            if let Some(parent) = row.parent {
                catalog
                    .parents
                    .entry(parent.to_ascii_lowercase())
                    .or_default()
                    .push(Form(index));
            }
            for context in row.contexts {
                if !catalog.contexts.contains(context) {
                    catalog.contexts.insert(context.clone());
                }
            }
        }
        catalog
    }

    fn decode(&self, block: usize) -> Vec<SyntaxRecord> {
        let compressed = &SYNTAX_DATA[self.rows.offsets[block]..self.rows.offsets[block + 1]];
        let bytes = miniz_oxide::inflate::decompress_to_vec(compressed)
            .expect("bundled syntax block must decompress");
        let mut rows: Vec<SyntaxRecord> =
            serde_json::from_slice(&bytes).expect("bundled syntax records must deserialize");
        let first = block * directory::BLOCK;
        for (i, row) in rows.iter_mut().enumerate() {
            row.summary = self.rows.entry(first + i).summary.to_owned();
            for option in &mut row.options {
                if let Some(description) = option_description(&row.name, &option.name) {
                    option.description = description.to_owned();
                }
            }
        }
        rows
    }

    fn record(&self, index: usize) -> &SyntaxRecord {
        #[cfg(test)]
        DETAIL_ROWS.update(|count| count + 1);
        if let Some(all) = self.all.get() {
            return &all[index];
        }
        let block = index / directory::BLOCK;
        &self.blocks[block].get_or_init(|| self.decode(block))[index % directory::BLOCK]
    }

    // Keep the public contiguous slice available without putting it on
    // the path of a single editor or MCP lookup.
    fn all_records(&self) -> &[SyntaxRecord] {
        self.all.get_or_init(|| {
            let mut all = Vec::with_capacity(self.rows.len());
            for (block, loaded) in self.blocks.iter().enumerate() {
                if let Some(group) = loaded.get() {
                    all.extend_from_slice(group);
                } else {
                    all.extend(self.decode(block));
                }
            }
            all
        })
    }
}

fn matching(index: &'static HashMap<String, Vec<Form>>, key: &str) -> &'static [Form] {
    index
        .get(&key.to_ascii_lowercase())
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(crate) fn named(name: &str) -> impl Iterator<Item = &'static SyntaxRecord> + use<> {
    matching(&catalog().names, name)
        .iter()
        .copied()
        .map(Form::record)
}

pub(crate) struct OptionHelp {
    pub name: &'static str,
    pub summary: &'static str,
}

/// Completion, signature help and option-name hovers need no grammar trees.
pub(crate) fn options(parent: &str) -> impl Iterator<Item = OptionHelp> + use<> {
    let catalog = catalog();
    matching(&catalog.parents, parent)
        .iter()
        .map(|form| catalog.rows.entry(form.0))
        .filter(|row| row.kind == "option")
        .map(|row| OptionHelp {
            name: row.name,
            summary: row.summary,
        })
}

/// Query exact names/aliases case-insensitively; keep spelling roles separate.
pub fn query(query: &SyntaxQuery) -> SyntaxQueryResult {
    let found = select(query);
    SyntaxQueryResult {
        records: found
            .records
            .iter()
            .copied()
            .map(Form::record)
            .cloned()
            .collect(),
        known_name: found.known_name,
        available_contexts: found.available_contexts,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Form(usize);

impl Form {
    pub(crate) fn record(self) -> &'static SyntaxRecord {
        catalog().record(self.0)
    }
}

pub(crate) struct Selection {
    pub records: Cow<'static, [Form]>,
    pub known_name: bool,
    pub available_contexts: Vec<String>,
}

impl Selection {
    /// Missing meanings outside the page still affect coverage. Both lists
    /// are in publication order irrespective of spelling or filter.
    pub(crate) fn missing_meanings(
        &self,
    ) -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
        let rows = &catalog().rows;
        rows.missing_descriptions
            .iter()
            .copied()
            .filter(|&i| self.records.binary_search(&Form(i)).is_ok())
            .map(|i| {
                let row = rows.entry(i);
                (
                    row.parent.unwrap_or_default(),
                    row.option.unwrap_or_default(),
                    row.name,
                )
            })
    }
}

/// Keep publication positions until the transport selects its page.
pub(crate) fn select(query: &SyntaxQuery) -> Selection {
    let catalog = catalog();
    let candidates = if let Some(name) = &query.name {
        matching(&catalog.names, name)
    } else if let Some(parent) = &query.parent {
        matching(&catalog.parents, parent)
    } else {
        &catalog.order
    };
    let known_name = query.name.is_none() || !candidates.is_empty();
    // Contexts describe the spelling before applying any secondary filter.
    let available_contexts = if query.name.is_some() {
        let mut values: Vec<_> = candidates
            .iter()
            .flat_map(|form| catalog.rows.entry(form.0).contexts.iter().cloned())
            .collect();
        values.sort_unstable();
        values.dedup();
        values
    } else {
        catalog.contexts.iter().cloned().collect()
    };
    let search = query.search.as_ref().map(|s| s.to_ascii_lowercase());
    // Name and parent indices are already ordered, including every alias.
    // Only a secondary filter needs to allocate a new list.
    let records = if query.kind.is_none()
        && query.context.is_none()
        && (query.name.is_none() || query.parent.is_none())
        && query.option.is_none()
        && query.slot.is_none()
        && search.is_none()
    {
        Cow::Borrowed(candidates)
    } else {
        let mut folded = String::new();
        let mut contains = |text: &str, search: &str| {
            folded.clear();
            folded.push_str(text);
            folded.make_ascii_lowercase();
            folded.contains(search)
        };
        Cow::Owned(
            candidates
                .iter()
                .copied()
                .filter(|form| {
                    let row = catalog.rows.entry(form.0);
                    query
                        .kind
                        .as_ref()
                        .is_none_or(|kind| row.kind.eq_ignore_ascii_case(kind))
                        && query.context.as_ref().is_none_or(|context| {
                            row.contexts.iter().any(|c| c.eq_ignore_ascii_case(context))
                        })
                        && query.parent.as_ref().is_none_or(|parent| {
                            row.parent.is_some_and(|p| p.eq_ignore_ascii_case(parent))
                        })
                        && query.option.as_ref().is_none_or(|option| {
                            row.kind == "option_value"
                                && row
                                    .option
                                    .is_some_and(|owner| owner.eq_ignore_ascii_case(option))
                        })
                        && query
                            .slot
                            .as_deref()
                            .is_none_or(|slot| row.kind == "syntax_value" && row.slot == Some(slot))
                        && search.as_ref().is_none_or(|search| {
                            contains(row.name, search)
                                || row.aliases.iter().any(|a| contains(a, search))
                                || contains(row.summary, search)
                        })
                })
                .collect(),
        )
    };
    Selection {
        records,
        known_name,
        available_contexts,
    }
}

/// Option facts are shared by written-source consumers and source-free lookup.
pub(crate) fn option_record(command: &str, option: &str) -> Option<&'static SyntaxRecord> {
    catalog().option_record(command, option)
}

impl Catalog {
    fn option_record(&self, command: &str, option: &str) -> Option<&SyntaxRecord> {
        ["command_option", "declaration_metadata"]
            .into_iter()
            .find_map(|context| {
                self.names
                    .get(&option.to_ascii_lowercase())?
                    .iter()
                    .find(|form| {
                        let row = self.rows.entry(form.0);
                        row.kind == "option"
                            && row.name.eq_ignore_ascii_case(option)
                            && row
                                .parent
                                .is_some_and(|owner| owner.eq_ignore_ascii_case(command))
                            && row
                                .contexts
                                .iter()
                                .any(|value| value.eq_ignore_ascii_case(context))
                    })
                    .map(|form| self.record(form.0))
            })
    }
}

/// Choices belonging to a proven written position.
pub(crate) fn slot_values(
    parent: Option<&str>,
    slot: &str,
) -> impl Iterator<Item = &'static SyntaxRecord> {
    written_slot(parent, slot)
        .into_iter()
        .flat_map(|entry| entry.values.iter().copied())
}

#[derive(Default)]
pub(crate) struct WrittenSlot {
    pub settings: Vec<&'static SyntaxRecord>,
    values: Vec<&'static SyntaxRecord>,
}

pub(crate) fn known_slot(slot: &str) -> bool {
    catalog().rows.iter().any(|row| row.slot == Some(slot))
}

/// Index the bundled paths once. Nested keys retain their case. Selection
/// reads just the matching group's records and keeps their published order.
pub(crate) fn written_slot(parent: Option<&str>, slot: &str) -> Option<&'static WrittenSlot> {
    #[derive(Default)]
    struct Slot {
        rows: Vec<usize>,
        detail: OnceLock<WrittenSlot>,
    }
    type Paths = BTreeMap<&'static str, Slot>;
    static SLOTS: OnceLock<BTreeMap<&'static str, Paths>> = OnceLock::new();
    let catalog = catalog();
    let slots = SLOTS.get_or_init(|| {
        let mut slots = BTreeMap::<_, Paths>::new();
        for (i, row) in catalog.rows.iter().enumerate() {
            if let Some(slot) = row.slot {
                slots
                    .entry(row.parent.unwrap_or_default())
                    .or_default()
                    .entry(slot)
                    .or_default()
                    .rows
                    .push(i);
            }
        }
        slots
    });
    let parent = parent.unwrap_or_default();
    let group = slots
        .get(parent)
        .or_else(|| slots.get(parent.to_ascii_lowercase().as_str()))?
        .get(slot)?;
    Some(group.detail.get_or_init(|| {
        let mut entry = WrittenSlot::default();
        for &index in &group.rows {
            match catalog.rows.entry(index).kind {
                "syntax_value" => entry.values.push(catalog.record(index)),
                "nested_setting" => entry.settings.push(catalog.record(index)),
                _ => {}
            }
        }
        entry
    }))
}

/// Block spelling and aliases from the same records used by syntax lookup.
pub fn is_block(name: &str) -> bool {
    editor_reference()
        .blocks
        .binary_search_by(|s| spelling_order(s, name))
        .is_ok()
}

/// Finite names in a context, optionally restricted to a role and owning head.
pub fn in_context<'a>(
    context: &'a str,
    kind: Option<&'a str>,
    parent: Option<&'a str>,
) -> impl Iterator<Item = &'static SyntaxRecord> + 'a {
    let catalog = catalog();
    catalog
        .rows
        .iter()
        .enumerate()
        .filter(move |(_, row)| {
            row.contexts.iter().any(|c| c.eq_ignore_ascii_case(context))
                && kind.is_none_or(|kind| row.kind.eq_ignore_ascii_case(kind))
                && parent
                    .is_none_or(|parent| row.parent.is_some_and(|p| p.eq_ignore_ascii_case(parent)))
        })
        .map(|(i, _)| catalog.record(i))
}

#[cfg(test)]
mod tests {
    use super::super::manual::description_is_fragment;
    use super::*;

    #[test]
    fn paged_records_round_trip_every_published_role_and_manual_override() {
        // A misplaced boundary or a selector lost during packing can make
        // a valid spelling return another role's values, sources or help.
        let original = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/engine/catalog/syntax_data.json"),
        )
        .unwrap();
        let published: Vec<SyntaxRecord> = serde_json::from_slice(&original).unwrap();
        let cold = Catalog::load();
        assert_eq!(cold.rows.len(), published.len());
        // Resolve out of order before a client requests the entire slice.
        for (i, mut expected) in published.into_iter().enumerate().rev() {
            let entry = cold.rows.entry(i);
            assert_eq!(entry.name, expected.name);
            assert_eq!(entry.kind, expected.kind);
            assert_eq!(entry.parent, expected.parent.as_deref());
            assert_eq!(entry.contexts, expected.contexts);
            assert_eq!(entry.aliases, expected.aliases);
            assert_eq!(entry.slot, expected.slot.as_deref());
            assert_eq!(entry.option, expected.option.as_deref());
            assert_eq!(
                cold.rows.missing_descriptions.binary_search(&i).is_ok(),
                expected
                    .value
                    .as_ref()
                    .is_some_and(|value| value.description.is_empty())
            );

            if !matches!(
                expected.kind.as_str(),
                "option_value" | "syntax_value" | "nested_setting"
            ) && let Some(help) = super::super::family_help::lookup(&expected.name)
            {
                expected.summary = help.to_owned();
            }
            if matches!(expected.kind.as_str(), "option" | "open_slot")
                && let Some(parent) = &expected.parent
                && let Some(doc) = option_description(parent, &expected.name)
            {
                expected.summary = doc.to_owned();
            }
            for option in &mut expected.options {
                if let Some(doc) = option_description(&expected.name, &option.name) {
                    option.description = doc.to_owned();
                }
            }
            let row = cold.record(i);
            assert_eq!(entry.summary, expected.summary, "{}", expected.id);
            assert_eq!(
                serde_json::to_value(row).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "{}",
                expected.id
            );
        }
        assert!(
            cold.all_records()
                .iter()
                .map(|r| &r.id)
                .eq(records().iter().map(|r| &r.id))
        );
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn broad_index_lookups_allocate_for_matches_and_keep_search_roles() {
        // Paging unfiltered results used to copy one position per published
        // record. An unsuccessful text search allocated the same full list.
        use crate::retained_memory::{Owner, Scope};
        for search in [
            None,
            Some("unknown token in a Dynare reference"),
            Some("FORECAST"),
            Some("VAR"),
            Some("@#"),
            Some("ρ"),
        ] {
            let query = SyntaxQuery {
                search: search.map(str::to_owned),
                ..Default::default()
            };
            let expected: Vec<_> = records()
                .iter()
                .filter(|row| {
                    search.is_none_or(|q| {
                        let q = q.to_ascii_lowercase();
                        std::iter::once(&row.name)
                            .chain(&row.aliases)
                            .chain([&row.summary])
                            .any(|text| text.to_ascii_lowercase().contains(&q))
                    })
                })
                .map(|r| &r.id)
                .collect();
            let owner = Owner::new();
            let found = {
                let _scope = Scope::enter(owner.clone());
                select(&query)
            };
            assert!(
                found
                    .records
                    .iter()
                    .map(|f| &f.record().id)
                    .eq(expected.iter().copied()),
                "{query:?}"
            );
            if search.is_none() || expected.is_empty() {
                assert!(
                    owner.peak_bytes() <= 8192,
                    "{} bytes for {query:?}",
                    owner.peak_bytes()
                );
            }
        }
    }

    #[test]
    fn in_context_only_loads_requested_values() {
        // Taking a prefix in Rust must not initialize the rest of the catalog.
        for (context, kind, parent) in [
            ("command_option", Some("option"), Some("ESTIMATION")),
            ("declaration_metadata", None, None),
            ("top_level", Some("command"), None),
        ] {
            let expected: Vec<_> = records()
                .iter()
                .filter(|r| {
                    r.contexts.iter().any(|c| c == context)
                        && kind.is_none_or(|k| r.kind == k)
                        && parent.is_none_or(|p| {
                            r.parent
                                .as_deref()
                                .is_some_and(|s| s.eq_ignore_ascii_case(p))
                        })
                })
                .map(|r| &r.id)
                .collect();
            assert!(!expected.is_empty());
            for n in [0, 1, 3, expected.len()] {
                DETAIL_ROWS.set(0);
                let actual: Vec<_> = in_context(&context.to_ascii_uppercase(), kind, parent)
                    .take(n)
                    .map(|r| &r.id)
                    .collect();
                assert_eq!(actual, &expected[..n.min(expected.len())], "{context}");
                assert_eq!(DETAIL_ROWS.get(), actual.len(), "{context} prefix of {n}");
            }
        }
    }

    #[test]
    fn written_slot_loads_only_its_own_settings_and_values() {
        // One nested setting used to initialize every detailed schema.
        // Parent spelling folds ASCII case, but nested paths stay exact.
        let mut slots = BTreeMap::new();
        for row in records() {
            if let Some(key) = row.slot.as_deref() {
                let parent = row.parent.as_deref().unwrap_or_default();
                slots
                    .entry((parent, key))
                    .or_insert_with(Vec::new)
                    .push(row);
            }
        }
        assert!(!slots.is_empty());
        for ((parent, key), expected) in slots {
            DETAIL_ROWS.set(0);
            let actual = written_slot(Some(&parent.to_ascii_uppercase()), key).unwrap();
            let reads = DETAIL_ROWS.get();
            assert!(
                reads <= expected.len(),
                "{reads} records loaded for {parent}.{key}"
            );
            for (kind, rows) in [
                ("syntax_value", &actual.values),
                ("nested_setting", &actual.settings),
            ] {
                assert!(
                    rows.iter()
                        .map(|r| &r.id)
                        .eq(expected.iter().filter(|r| r.kind == kind).map(|r| &r.id)),
                    "{parent}.{key} {kind}"
                );
            }
            assert!(std::ptr::eq(
                actual,
                written_slot(Some(parent), key).unwrap()
            ));
        }
    }

    #[cfg(feature = "mcp-reuse")]
    #[test]
    fn first_option_lookup_keeps_unrelated_details_out_of_memory() {
        // Hover and dynare_syntax used to decode every option domain for
        // one spelling. Exercise a fresh owner even in a warm test process.
        use crate::retained_memory::{Owner, Scope};
        for (parent, key) in [
            ("estimation", "graph_format"),
            ("pac_model", "kind"),
            ("stoch_simul", "order"),
        ] {
            let owner = Owner::new();
            let _scope = Scope::enter(owner.clone());
            let cold = Catalog::load();
            let row = cold.option_record(parent, key).unwrap();
            assert_eq!(row.parent.as_deref(), Some(parent));
            assert_eq!(row.name, key);
            let again = cold
                .option_record(&parent.to_ascii_uppercase(), &key.to_ascii_uppercase())
                .unwrap();
            assert!(std::ptr::eq(row, again));
            assert!(
                owner.peak_bytes() <= 2 * 1024 * 1024,
                "{} bytes for {parent}.{key}",
                owner.peak_bytes()
            );
        }
    }

    // Case folding, alias expansion and optional @# must not hide another
    // role with the same spelling or change the order seen on later pages.
    #[test]
    fn every_spelling_selects_its_roles_in_reference_order() {
        let mut expected = BTreeMap::<String, Vec<&SyntaxRecord>>::new();
        for row in records() {
            let mut spellings = row.aliases.clone();
            spellings.push(row.name.clone());
            if row.kind == "macro_directive" {
                spellings.push(row.name.trim_start_matches("@#").into());
            }
            for spelling in spellings {
                let roles = expected.entry(spelling.to_ascii_uppercase()).or_default();
                if roles.last().is_none_or(|last| last.id != row.id) {
                    roles.push(row);
                }
            }
        }
        let editor = editor_reference();
        assert!(
            editor
                .names
                .iter()
                .map(|s| s.to_ascii_uppercase())
                .collect::<BTreeSet<_>>()
                .iter()
                .eq(expected.keys())
        );
        for (name, roles) in expected {
            assert!(editor.known(&name), "{name}");
            assert_eq!(
                is_block(&name),
                roles.iter().any(|r| r.kind == "block"),
                "{name}"
            );
            assert_eq!(
                editor.directive(&name).map(|heading| heading.name),
                roles
                    .iter()
                    .find(|r| r.kind == "macro_directive")
                    .map(|r| r.name.as_str()),
                "{name}"
            );
            let result = query(&SyntaxQuery {
                name: Some(name.clone()),
                ..Default::default()
            });
            assert!(result.known_name, "{name}");
            assert!(
                result
                    .records
                    .iter()
                    .map(|row| &row.id)
                    .eq(roles.iter().map(|row| &row.id)),
                "{name}"
            );
            let contexts: std::collections::BTreeSet<_> =
                roles.iter().flat_map(|row| &row.contexts).collect();
            assert!(result.available_contexts.iter().eq(contexts), "{name}");
        }
    }

    #[test]
    fn editor_headings_keep_published_roles_help_and_recoverable_prefixes() {
        // A compact first lookup must preserve the actual display order,
        // help overrides and every partial spelling accepted by recovery.
        let editor = editor_reference();
        let mut expected = records().iter().filter(|r| {
            matches!(
                r.kind.as_str(),
                "command"
                    | "block"
                    | "declaration"
                    | "body_keyword"
                    | "function"
                    | "operator"
                    | "macro_function"
                    | "macro_directive"
            )
        });
        for heading in editor.headings() {
            let row = expected
                .next()
                .unwrap_or_else(|| panic!("extra heading {}", heading.name));
            assert_eq!(heading.name, row.name);
            assert_eq!(heading.aliases, row.aliases, "{}", row.id);
            assert_eq!(heading.kind, row.kind, "{}", row.id);
            assert_eq!(heading.parent, row.parent.as_deref(), "{}", row.id);
            assert_eq!(heading.contexts, row.contexts, "{}", row.id);
            assert_eq!(heading.signatures, row.signatures, "{}", row.id);
            assert_eq!(heading.summary, row.summary, "{}", row.id);
        }
        assert!(expected.next().is_none());
        let names: BTreeSet<_> = in_context("top_level", None, None)
            .map(|row| row.name.to_ascii_lowercase())
            .collect();
        assert!(
            names
                .iter()
                .map(String::as_str)
                .eq(editor.top_level.iter().copied())
        );
        for name in &names {
            for (end, _) in name.char_indices().chain([(name.len(), ' ')]) {
                let prefix = &name[..end];
                assert!(
                    editor.top_level_prefix(&prefix.to_ascii_uppercase()),
                    "{prefix}"
                );
                let extended = format!("{prefix} ");
                assert_eq!(
                    editor.top_level_prefix(&extended),
                    names.iter().any(|name| name.starts_with(&extended)),
                    "{extended:?}"
                );
            }
        }
    }

    #[test]
    fn option_help_keeps_complete_standalone_descriptions() {
        // Guards truncated abbreviations and raw manual citation roles in both
        // contextual syntax results and the fallback used by editor hover.
        for (parent, name) in [
            ("identification", "no_identification_minimal"),
            ("ms_variance_decomposition", "no_error_bands"),
            ("perfect_foresight_solver", "no_homotopy"),
            ("estimation", "filter_decomposition"),
            ("identification", "max_dim_subsets_groups"),
        ] {
            let rows = query(&SyntaxQuery {
                name: Some(name.into()),
                parent: Some(parent.into()),
                ..Default::default()
            });
            let summary = &rows.records.first().expect(name).summary;
            assert!(!description_is_fragment(summary), "{name}: {summary}");
            assert!(!summary.contains(":cite") && !summary.contains("above"));
            let fallback = super::super::option_doc(name);
            assert!(!description_is_fragment(fallback), "{name}: {fallback}");
            assert!(!fallback.contains(":cite") && !fallback.contains("above"));
        }
    }

    #[test]
    fn occbin_check_ahead_limits_explain_runtime_defaults() {
        // Guards confusing the runtime default with an accepted written value.
        for (name, target, parents) in [
            (
                "simul_max_check_ahead_periods",
                "simulation",
                &["occbin_setup", "occbin_solver"][..],
            ),
            (
                "smoother_max_check_ahead_periods",
                "smoother",
                &["occbin_setup"][..],
            ),
            (
                "likelihood_max_check_ahead_periods",
                "likelihood",
                &["occbin_setup"][..],
            ),
        ] {
            for parent in parents {
                let rows = query(&SyntaxQuery {
                    name: Some(name.into()),
                    parent: Some((*parent).into()),
                    ..Default::default()
                });
                let summary = &rows.records.first().expect(name).summary;
                assert!(summary.contains(target), "{parent}/{name}: {summary}");
                assert!(
                    summary.contains("Inf") && summary.contains("integer"),
                    "{parent}/{name}: {summary}"
                );
                if *parent == "occbin_solver" {
                    assert!(summary.contains("occbin_setup"), "{summary}");
                }
            }
        }
    }

    #[test]
    fn option_help_keeps_file_periods_and_loaded_results_in_context() {
        // Guards substituting date-only setup help for file observation numbers,
        // and describing only when load_results_after_load_mh can be used.
        for (parent, name) in [
            ("histval_file", "first_simulation_period"),
            ("initval_file", "first_simulation_period"),
            ("initval_file", "last_simulation_period"),
        ] {
            let rows = query(&SyntaxQuery {
                name: Some(name.into()),
                parent: Some(parent.into()),
                ..Default::default()
            });
            let text = &rows.records.first().expect(name).summary;
            assert!(
                text.contains("observation number or date"),
                "{parent}/{name}: {text}"
            );
        }
        for name in ["first_simulation_period", "last_simulation_period"] {
            let rows = query(&SyntaxQuery {
                name: Some(name.into()),
                parent: Some("perfect_foresight_setup".into()),
                ..Default::default()
            });
            let text = &rows.records.first().expect(name).summary;
            assert!(
                text.contains("date") && !text.contains("observation number"),
                "{name}: {text}"
            );
        }
        let rows = query(&SyntaxQuery {
            name: Some("load_results_after_load_mh".into()),
            parent: Some("estimation".into()),
            ..Default::default()
        });
        let text = &rows.records.first().unwrap().summary;
        assert!(
            text.contains("load previously computed convergence diagnostics"),
            "{text}"
        );
        assert!(text.contains("instead of recomputing"), "{text}");
    }

    #[test]
    fn published_records_have_unique_selectors_and_usable_shapes() {
        // Guards ambiguous record selection and incomplete reference payloads after regeneration.
        let mut ids = std::collections::HashSet::new();
        for row in records() {
            assert!(ids.insert(&row.id), "duplicate syntax identity {}", row.id);
            assert!(
                !row.name.is_empty() && !row.contexts.is_empty(),
                "{}",
                row.id
            );
            assert!(
                !row.signatures.is_empty(),
                "{} has no accepted shape",
                row.id
            );
            assert!(!row.grammar_sources.is_empty(), "{} has no source", row.id);
            assert!(
                row.summary
                    != format!(
                        "Dynare {} {}.",
                        row.name.replace('_', " "),
                        row.kind.replace('_', " ")
                    )
                    || matches!(row.kind.as_str(), "operator" | "delimiter"),
                "{} has no explanation",
                row.id
            );
            for option in &row.options {
                assert!(
                    !option.signatures.is_empty() && !option.value_rules.is_empty(),
                    "{}/{}",
                    row.name,
                    option.name
                );
                assert!(
                    !option.grammar_sources.is_empty(),
                    "{}/{}",
                    row.name,
                    option.name
                );
            }
        }
    }

    #[test]
    fn spelling_roles_and_context_refusals_are_distinct() {
        // Guards confusing a model-only function with the equally spelled option.
        let forms = query(&SyntaxQuery {
            name: Some("diff".into()),
            ..Default::default()
        });
        assert!(
            forms
                .records
                .iter()
                .any(|r| r.contexts == ["model_expression"])
        );
        assert!(
            forms
                .records
                .iter()
                .any(|r| r.kind == "option"
                    && r.parent.as_deref() == Some("plot_shock_decomposition"))
        );
        let wrong = query(&SyntaxQuery {
            name: Some("diff".into()),
            context: Some("macro_expression".into()),
            ..Default::default()
        });
        assert!(wrong.known_name);
        assert!(wrong.records.is_empty());
        assert!(
            wrong
                .available_contexts
                .contains(&"model_expression".to_owned())
        );
        let unknown = query(&SyntaxQuery {
            name: Some("not_a_dynare_function".into()),
            ..Default::default()
        });
        assert!(!unknown.known_name);
    }

    #[test]
    fn punctuation_queries_keep_the_consuming_grammar_context() {
        // Guards claiming that block updates, equation relations or macro
        // assignments are ordinary/model/macro expression operators.
        for name in ["+=", "*="] {
            let accepted = query(&SyntaxQuery {
                name: Some(name.into()),
                context: Some("block_body".into()),
                parent: Some("endval".into()),
                ..Default::default()
            });
            assert!(
                accepted
                    .records
                    .iter()
                    .any(|r| r.signatures.iter().any(|s| s.contains(name)))
            );
            for context in ["expression", "model_expression", "macro_expression"] {
                let wrong = query(&SyntaxQuery {
                    name: Some(name.into()),
                    context: Some(context.into()),
                    ..Default::default()
                });
                assert!(
                    wrong.known_name && wrong.records.is_empty(),
                    "{name}: {context}"
                );
            }
            assert!(
                query(&SyntaxQuery {
                    name: Some(name.into()),
                    parent: Some("initval".into()),
                    ..Default::default()
                })
                .records
                .is_empty()
            );
        }
        for name in ["=", "⟂", ";", "@{"] {
            for context in ["expression", "model_expression", "macro_expression"] {
                assert!(
                    query(&SyntaxQuery {
                        name: Some(name.into()),
                        context: Some(context.into()),
                        ..Default::default()
                    })
                    .records
                    .is_empty(),
                    "{name}: {context}"
                );
            }
        }
        assert!(
            !query(&SyntaxQuery {
                name: Some("=".into()),
                context: Some("macro_directive".into()),
                ..Default::default()
            })
            .records
            .is_empty()
        );
        assert!(
            !query(&SyntaxQuery {
                name: Some("⟂".into()),
                context: Some("block_body".into()),
                parent: Some("model".into()),
                ..Default::default()
            })
            .records
            .is_empty()
        );
        assert!(
            !query(&SyntaxQuery {
                name: Some("@{".into()),
                context: Some("macro_interpolation".into()),
                ..Default::default()
            })
            .records
            .is_empty()
        );
        for name in ["==", ",", "(", ")"] {
            for context in ["expression", "model_expression", "macro_expression"] {
                assert!(
                    !query(&SyntaxQuery {
                        name: Some(name.into()),
                        context: Some(context.into()),
                        ..Default::default()
                    })
                    .records
                    .is_empty(),
                    "{name}: {context}"
                );
            }
        }
    }

    #[test]
    fn canonical_option_spelling_survives_case_insensitive_lookup() {
        // Guards lowercasing the official written name in completion/reference data.
        for spelling in ["Nsam", "nsam", "NSAM"] {
            let result = query(&SyntaxQuery {
                name: Some(spelling.into()),
                parent: Some("sensitivity".into()),
                ..Default::default()
            });
            assert!(
                result
                    .records
                    .iter()
                    .any(|r| r.name == "Nsam"
                        && r.signatures.iter().all(|s| s.starts_with("Nsam =")))
            );
        }
        let sensitivity = query(&SyntaxQuery {
            name: Some("sensitivity".into()),
            kind: Some("command".into()),
            ..Default::default()
        });
        assert!(
            sensitivity
                .records
                .iter()
                .any(|r| r.options.iter().any(|o| o.name == "Nsam"))
        );
        assert!(
            super::super::command_options("sensitivity")
                .iter()
                .any(|(name, _)| *name == "Nsam")
        );
    }

    #[test]
    fn lexical_requests_do_not_read_editor_documentation() {
        // A symbol miss and the block checks on the way to a command
        // used to decode every signature and completion summary.
        HEADING_READS.set(0);
        let editor = editor_reference();
        for (word, known, block) in [
            ("MoDeL", true, true),
            ("PRIORS", true, true),
            ("stoch_simul", true, false),
            ("local_name_not_in_the_catalog", false, false),
        ] {
            assert_eq!(is_block(word), block);
            assert_eq!(editor.known(word), known);
        }
        assert!(editor.top_level_prefix("StOcH_"));
        assert_eq!(HEADING_READS.get(), 0);
        assert!(editor_reference().directive("define").is_some());
        assert_ne!(HEADING_READS.get(), 0);
    }

    #[test]
    fn aliases_arity_and_macro_casts_come_from_the_pin() {
        // Guards alias lookup, lost alternate arities and model/macro syntax mixing.
        assert!(is_block("PRIORS"));
        let normcdf = query(&SyntaxQuery {
            name: Some("normcdf".into()),
            context: Some("model_expression".into()),
            ..Default::default()
        });
        assert!(
            normcdf.records[0]
                .signatures
                .iter()
                .any(|s| s.matches(',').count() == 2)
        );
        assert!(
            normcdf.records[0]
                .signatures
                .iter()
                .any(|s| !s.contains(','))
        );
        let cast = query(&SyntaxQuery {
            name: Some("real".into()),
            context: Some("macro_expression".into()),
            ..Default::default()
        });
        assert!(
            cast.records[0]
                .signatures
                .iter()
                .any(|s| s.starts_with("(real)"))
        );
        let priors = query(&SyntaxQuery {
            name: Some("priors".into()),
            kind: Some("block".into()),
            ..Default::default()
        });
        assert!(
            priors
                .records
                .iter()
                .any(|r| r.signatures.iter().any(|s| s.starts_with("priors")))
        );
    }

    #[test]
    fn option_keys_and_open_slots_are_safe_to_suggest() {
        // Guards suggesting internal storage keys or a literal generic partition key.
        let model = query(&SyntaxQuery {
            name: Some("model".into()),
            ..Default::default()
        });
        assert!(model.records.iter().any(|r| {
            r.options
                .iter()
                .any(|o| o.name == "heterogeneity" && !o.signatures.is_empty())
        }));
        assert!(
            query(&SyntaxQuery {
                parent: Some("shock_decomposition".into()),
                name: Some("nograph".into()),
                ..Default::default()
            })
            .records
            .iter()
            .all(|r| r.signatures == ["nograph"])
        );
        assert!(
            query(&SyntaxQuery {
                name: Some("shock_decomposition_nograph".into()),
                ..Default::default()
            })
            .records
            .is_empty()
        );
        assert!(
            query(&SyntaxQuery {
                name: Some("<partition_name>".into()),
                parent: Some("var".into()),
                ..Default::default()
            })
            .records
            .iter()
            .all(|r| r.kind == "open_slot")
        );
        assert!(
            !super::super::command_options("var")
                .iter()
                .any(|(n, _)| *n == "name")
        );
        assert!(
            !super::super::command_options("sbvar")
                .iter()
                .any(|(n, _)| *n == "data")
        );
    }
}
