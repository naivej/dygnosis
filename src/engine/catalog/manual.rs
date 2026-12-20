//! Manual help shared by the syntax build and command option queries.
use super::{catalog_data, option_names};
use catalog_data::{FAMILY_COMMAND_HELP, FAMILY_OPERATOR_HELP};
use std::collections::HashMap;
use std::sync::OnceLock;

/// Short help for the semi-structural command, block, and operator names.
pub(crate) fn family_help(name: &str) -> Option<&'static str> {
    FAMILY_COMMAND_HELP
        .iter()
        .chain(FAMILY_OPERATOR_HELP)
        .find_map(|(key, help)| key.eq_ignore_ascii_case(name).then_some(*help))
}

pub(super) fn command_map() -> &'static HashMap<&'static str, Vec<(&'static str, &'static str)>> {
    static MAP: OnceLock<HashMap<&'static str, Vec<(&'static str, &'static str)>>> =
        OnceLock::new();
    MAP.get_or_init(|| {
        let mut map: HashMap<_, Vec<_>> = catalog_data::COMMAND_OPTIONS
            .iter()
            .map(|(head, entries)| (*head, entries.to_vec()))
            .collect();
        for &(head, names) in option_names::COMMAND_OPTION_NAMES {
            let old = map.remove(head).unwrap_or_default();
            let options = names
                .iter()
                .filter(|name| {
                    !matches!(
                        (head, **name),
                        ("var" | "varexo" | "varexo_det" | "parameters", "name")
                    )
                })
                .map(|&name| {
                    let doc = old
                        .iter()
                        .find(|(old_name, _)| old_name.eq_ignore_ascii_case(name))
                        .map(|(_, doc)| *doc)
                        .unwrap_or_else(|| option_doc(name));
                    (name, doc)
                })
                .collect();
            map.insert(head, options);
        }
        // Fixed heads with no opener options still have a known empty catalog.
        for &head in option_names::COMMAND_HEADS {
            map.entry(head).or_default();
        }
        map
    })
}

fn option_doc_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| catalog_data::OPTION_DOCS.iter().copied().collect())
}

/// `(option, description)` pairs for `command` (empty if unknown).
///
/// The name is lowercased. `command_options("")` is empty.
pub fn command_options(command: &str) -> &'static [(&'static str, &'static str)] {
    command_map()
        .get(command.to_lowercase().as_str())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// One-line manual description for an option name (empty if none).
///
/// Does not case-fold: `option_doc("Nsam")` has the sensitivity doc;
/// `option_doc("nsam")` is `""`.
pub fn option_doc(option: &str) -> &'static str {
    option_doc_map().get(option).copied().unwrap_or("")
}

pub(crate) fn option_description(parent: &str, key: &str) -> Option<&'static str> {
    let (_, description) = command_options(parent)
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))?;
    (!description.is_empty() && !description_is_fragment(description)).then_some(*description)
}

pub(crate) fn description_is_fragment(description: &str) -> bool {
    let text = description.trim();
    text.ends_with('(')
        || text.ends_with("see")
        || text.ends_with("...")
        || text.ends_with("i.e.")
        || text.ends_with("e.g.")
        || text.contains("<first_obs =")
        || text.contains(":noindex:")
        || text.matches('(').count() != text.matches(')').count()
}
