//! The fields used by spelling lookup, hover, completion and signature help.
//! The build reads these fields directly from the published syntax records.

#[derive(serde::Deserialize)]
pub(crate) struct Heading<T = String, L = Vec<T>> {
    pub name: T,
    pub aliases: L,
    pub kind: T,
    pub contexts: L,
    pub parent: Option<T>,
    pub signatures: L,
    pub summary: T,
}

pub(crate) fn spellings<'a>(
    name: &'a str,
    aliases: &'a [impl AsRef<str>],
    kind: &str,
) -> impl Iterator<Item = &'a str> {
    let directive = (kind == "macro_directive").then(|| name.trim_start_matches("@#"));
    std::iter::once(name)
        .chain(aliases.iter().map(AsRef::as_ref))
        .chain(directive)
}
