// Bind syntax continuations to the reference data and code in this build.
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

#[path = "src/engine/catalog/catalog_data.rs"]
#[allow(dead_code)] // Includes editor-only text.
mod catalog_data;
#[path = "src/engine/catalog/syntax/directory.rs"]
mod directory;
#[path = "src/engine/catalog/family_help.rs"]
mod family_help;
#[path = "src/engine/catalog/syntax/heading.rs"]
mod heading;
#[path = "src/engine/catalog/manual.rs"]
mod manual;
#[path = "src/engine/catalog/option_names.rs"]
mod option_names;

fn editor_reference(output: &std::path::Path, mut rows: Vec<heading::Heading>) -> Vec<u8> {
    use std::collections::BTreeSet;
    let mut names = BTreeSet::new();
    let mut top_level = BTreeSet::new();
    let mut blocks = BTreeSet::new();
    for row in &rows {
        for word in heading::spellings(&row.name, &row.aliases, &row.kind) {
            let name = word.to_ascii_lowercase();
            if row.kind == "block" {
                blocks.insert(name.clone());
            }
            names.insert(name);
        }
        if row
            .contexts
            .iter()
            .any(|context| context.eq_ignore_ascii_case("top_level"))
        {
            top_level.insert(row.name.to_ascii_lowercase());
        }
    }
    rows.retain(|row| {
        matches!(
            row.kind.as_str(),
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
    // Name tests and lexical block tracking never require signature text.
    for (file, words) in [
        ("names", names),
        ("top_level", top_level),
        ("blocks", blocks),
    ] {
        let mut text = String::new();
        for word in words {
            assert!(!word.contains('\0'), "unexpected NUL in syntax spelling");
            text.push_str(&word);
            text.push('\0');
        }
        fs::write(output.join(file), text).expect("write editor spellings");
    }
    // Each row begins with three scalar fields. Each following list
    // stores its length and its fields, including an optional parent.
    // The reader can borrow both the fields and consecutive lists.
    let mut text = String::new();
    let mut push = |word: &str| {
        assert!(!word.contains('\0'), "unexpected NUL in editor heading");
        text.push_str(word);
        text.push('\0');
    };
    for row in &rows {
        push(&row.name);
        push(&row.kind);
        push(family_help::lookup(&row.name).unwrap_or(&row.summary));
        for list in [
            row.parent.as_slice(),
            row.aliases.as_slice(),
            &row.contexts,
            &row.signatures,
        ] {
            push(&list.len().to_string());
            for word in list {
                push(word);
            }
        }
    }
    text.into_bytes()
}

/// Repeated names and descriptions share one string. The dictionary is
/// written in first-use order so builds do not depend on map iteration.
fn intern<T: Ord + ToOwned + ?Sized>(
    map: &mut std::collections::BTreeMap<T::Owned, u16>,
    table: &mut Vec<T::Owned>,
    value: &T,
) -> u16
where
    T::Owned: Ord,
{
    if let Some(id) = map.get(value) {
        return *id;
    }
    let id = u16::try_from(table.len()).expect("too many distinct syntax fields");
    table.push(value.to_owned());
    map.insert(value.to_owned(), id);
    id
}

fn summary(header: &heading::Heading) -> &str {
    let manual = match header.kind.as_str() {
        "option_value" | "syntax_value" | "nested_setting" => None,
        "option" | "open_slot" => header
            .parent
            .as_deref()
            .and_then(|head| manual::option_description(head, &header.name))
            .or_else(|| family_help::lookup(&header.name)),
        _ => family_help::lookup(&header.name),
    };
    manual.unwrap_or(&header.summary)
}

fn write_reference(output: &std::path::Path, bytes: &[u8]) {
    use miniz_oxide::deflate::compress_to_vec;
    use serde::Deserialize;

    let mut rows: Vec<serde_json::Value> =
        serde_json::from_slice(bytes).expect("read pinned syntax records");
    let mut headings = Vec::with_capacity(rows.len());
    let mut index = directory::Directory {
        offsets: vec![0],
        ..Default::default()
    };
    let mut data = Vec::new();
    let mut words = std::collections::BTreeMap::new();
    let mut lists = std::collections::BTreeMap::new();
    let mut word = |s: &str| intern(&mut words, &mut index.words, s);
    let mut list = |s: &[String]| intern(&mut lists, &mut index.lists, s);
    for group in rows.chunks_mut(directory::BLOCK) {
        for row in &mut *group {
            let header: heading::Heading =
                heading::Heading::deserialize(&*row).expect("read pinned syntax heading");
            // Search and option lists need summaries before any detailed
            // record is requested. Store each summary in the directory.
            row["summary"] = serde_json::Value::String(String::new());
            index.name.push(word(&header.name));
            index.kind.push(word(&header.kind));
            index.summary.push(word(summary(&header)));
            index.parent.push(header.parent.as_deref().map(&mut word));
            index.contexts.push(list(&header.contexts));
            index.aliases.push(list(&header.aliases));
            index.option.push(row["option"].as_str().map(&mut word));
            index.slot.push(row["slot"].as_str().map(&mut word));
            if row["value"]["description"].as_str() == Some("") {
                index.missing_descriptions.push(headings.len());
            }
            headings.push(header);
        }
        let block = serde_json::to_vec(group).expect("encode syntax records");
        data.extend(compress_to_vec(&block, 9));
        index.offsets.push(data.len());
    }
    fs::write(output.join("syntax.deflate"), data).expect("write syntax records");
    let index = serde_json::to_vec(&index).expect("encode syntax directory");
    for (name, bytes) in [
        ("headings", editor_reference(output, headings)),
        ("directory", index),
    ] {
        fs::write(
            output.join(format!("{name}.deflate")),
            compress_to_vec(&bytes, 9),
        )
        .expect("write compressed syntax index");
    }
}

fn main() {
    const SYNTAX: &str = "src/engine/catalog/syntax_data.json";
    const FILES: &[&str] = &[
        SYNTAX,
        "src/engine/catalog/syntax.rs",
        "src/engine/catalog/syntax/heading.rs",
        "src/engine/catalog/syntax/directory.rs",
        "src/engine/catalog/mod.rs",
        "src/engine/catalog/manual.rs",
        "src/engine/catalog/family_help.rs",
        "src/engine/catalog/catalog_data.rs",
        "src/engine/catalog/option_names.rs",
        "src/mcp/canonical.rs",
        "src/mcp/result.rs",
    ];
    let mut hash = Sha256::new();
    for path in FILES {
        println!("cargo:rerun-if-changed={path}");
        let bytes = fs::read(path).unwrap_or_else(|err| panic!("Read {path}: {err}"));
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
        if *path == SYNTAX {
            // Both executables carry the same pinned reference. Preserve its
            // original fingerprint and compress it only at build time.
            let output = PathBuf::from(env::var_os("OUT_DIR").unwrap());
            write_reference(&output, &bytes);
        }
    }
    println!(
        "cargo:rustc-env=DYGNOSIS_SYNTAX_REVISION={:x}",
        hash.finalize()
    );
}
