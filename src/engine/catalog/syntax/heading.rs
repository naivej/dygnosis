//! The fields used by spelling lookup, hover, completion and signature help.
//! The build reads these fields directly from the published syntax records.

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct Heading {
    pub name: String,
    pub aliases: Vec<String>,
    pub kind: String,
    pub contexts: Vec<String>,
    pub parent: Option<String>,
    pub signatures: Vec<String>,
    pub summary: String,
}

pub(crate) fn spellings<'a>(
    name: &'a str,
    aliases: &'a [String],
    kind: &str,
) -> impl Iterator<Item = &'a str> {
    let directive = (kind == "macro_directive").then(|| name.trim_start_matches("@#"));
    std::iter::once(name)
        .chain(aliases.iter().map(String::as_str))
        .chain(directive)
}
