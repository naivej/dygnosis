//! Path resolution for Dynare `@#include` directives.
//!
//! Search order matches Python `resolve_include_path` (not a line-for-line port):
//! absolute path; including-file directory; configured `search_paths`; then
//! virtual `known_paths` (exact, then unique suffix).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Normalize a directive filename's separators (`\` → `/`).
pub fn normalize_separators(filename: &str) -> String {
    filename.replace('\\', "/")
}

/// Lookup identity for supplied paths. It never reads the host filesystem and
/// keeps case, root prefixes and relative leading `..` segments.
pub(crate) fn supplied_path_key(path: &str) -> String {
    let path = normalize_separators(path);
    let (scheme, path) = path
        .find("://")
        .map(|index| path.split_at(index + 3))
        .unwrap_or(("", path.as_str()));
    let prefix = if path.starts_with("//") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let drive = path.as_bytes().get(1) == Some(&b':');
    let protected = if !scheme.is_empty() && !path.starts_with('/') {
        1
    } else if prefix == "//" {
        2
    } else {
        usize::from(drive)
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.len() > protected && parts.last() != Some(&"..") => {
                parts.pop();
            }
            ".." if prefix.is_empty() && !drive && scheme.is_empty() => parts.push(part),
            ".." => {}
            part => parts.push(part),
        }
    }
    format!("{scheme}{prefix}{}", parts.join("/"))
}

/// Coerce a `file://` URI or plain path to a [`PathBuf`].
pub fn uri_to_path(uri_or_path: &str) -> PathBuf {
    if let Some(after) = uri_or_path.strip_prefix("file://") {
        let decoded = percent_decode(after);
        let path = strip_file_netloc(&decoded);
        let path = strip_windows_drive_slash(&path);
        return PathBuf::from(path);
    }
    PathBuf::from(uri_or_path)
}

/// Canonical dictionary key for a workspace path (`normcase` on Windows).
pub fn path_key(path: &Path) -> String {
    let absolute = make_absolute(path);
    normcase(&absolute)
}

/// Input guards require a fresh successful lookup. Normalize its result
/// directly instead of opening the canonical path a second time.
pub(super) fn file_identity(path: &Path) -> Option<String> {
    let path = strip_verbatim(std::fs::canonicalize(path).ok()?);
    Some(if path.is_absolute() {
        normcase(&path)
    } else {
        path_key(&path)
    })
}

/// Resolve the same document alias once across a synchronous source read.
/// Only URI-to-key conversion is scoped. Candidate resolution, independent
/// input byte checks and filesystem identities always observe the filesystem.
#[derive(Default)]
struct FileKeys {
    entries: HashMap<String, String>,
    editor_only: bool,
}

fn install_keys(editor_only: bool) -> impl Drop {
    // The guard restores this thread's previous scope, even on unwind. Do
    // not let it cross a suspension point on an async worker.
    struct Restore(Option<FileKeys>, std::marker::PhantomData<std::rc::Rc<()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            READ_KEYS.set(self.0.take());
        }
    }
    let previous = READ_KEYS.replace(Some(FileKeys {
        editor_only,
        ..Default::default()
    }));
    Restore(previous, std::marker::PhantomData)
}

/// Resolve a displayed file URI once for a synchronous editor mutation.
/// The worker snapshot and its eventual commit must each start a new scope.
/// No native paths, candidate checks or input proofs use these entries.
#[must_use]
pub(crate) fn observe_editor_uris() -> impl Drop {
    install_keys(true)
}

thread_local! {
    static READ_KEYS: RefCell<Option<FileKeys>> = const { RefCell::new(None) };
    #[cfg(test)]
    pub(super) static CANDIDATE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    pub(crate) static PATH_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn with_verified_keys<T>(read: impl Fn() -> T) -> T {
    // Editor reads may be retried once with independent path lookups.
    read_verified_keys(&read, |stale| {
        drop(stale);
        read()
    })
}

/// A capture consumes its input and must refuse a changed alias instead of
/// relabeling the earlier facts. Keep the fallback outside the key cache.
pub(crate) fn read_verified_keys<T>(read: impl FnOnce() -> T, on_change: impl FnOnce(T) -> T) -> T {
    let _restore = install_keys(false);
    let result = read();
    let keys = READ_KEYS.take().expect("active path read");
    if keys.entries.iter().all(|(uri, key)| file_key(uri) == *key) {
        return result;
    }
    on_change(result)
}

/// Normalize a URI or path string to a [`path_key`].
pub fn normalize_uri(uri_or_path: &str) -> String {
    if is_virtual_uri(uri_or_path) {
        return uri_or_path.to_owned();
    }
    READ_KEYS.with_borrow_mut(|scope| {
        let Some(keys) = scope else {
            return file_key(uri_or_path);
        };
        if keys.editor_only && !uri_or_path.starts_with("file:") {
            return file_key(uri_or_path);
        }
        if let Some(key) = keys.entries.get(uri_or_path) {
            return key.clone();
        }
        let key = file_key(uri_or_path);
        // A verified read will check every captured alias again. An edit
        // shares only existing file URIs for the open views and reports.
        let limit = if keys.editor_only { 256 } else { 16 };
        if keys.entries.len() < limit {
            keys.entries.insert(uri_or_path.to_owned(), key.clone());
        }
        key
    })
}

fn file_key(uri_or_path: &str) -> String {
    #[cfg(test)]
    PATH_LOOKUPS.with(|count| count.set(count.get() + 1));
    path_key(&uri_to_path(uri_or_path))
}

pub(crate) fn is_virtual_uri(uri_or_path: &str) -> bool {
    uri_or_path.split_once(':').is_some_and(|(scheme, _)| {
        scheme.len() > 1
            && scheme != "file"
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// Walk up from `start_path` to the nearest directory containing `.git`.
///
/// If none is found, the filesystem root is returned.
pub fn find_workspace_root(start_path: &Path) -> PathBuf {
    let mut current = make_absolute(start_path);
    if current.is_file()
        && let Some(parent) = current.parent()
    {
        current = parent.to_path_buf();
    }
    loop {
        if current.join(".git").exists() {
            return current;
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent.to_path_buf(),
            _ => return current,
        }
    }
}

/// Resolve a literal `@#include` filename to an absolute path, or `None`.
pub fn resolve_include_path(
    directive_filename: &str,
    including_file_uri_or_path: &str,
    search_paths: &[PathBuf],
    known_paths: Option<&HashSet<String>>,
) -> Option<PathBuf> {
    resolve_include_path_inner(
        directive_filename,
        including_file_uri_or_path,
        search_paths,
        known_paths,
        true,
    )
}

/// Scoped LSP roots use only explicit candidates, never another root's virtual suffix match.
pub(crate) fn resolve_scoped_include_path(
    directive_filename: &str,
    including_file_uri_or_path: &str,
    search_paths: &[PathBuf],
    known_paths: Option<&HashSet<String>>,
) -> Option<PathBuf> {
    resolve_include_path_inner(
        directive_filename,
        including_file_uri_or_path,
        search_paths,
        known_paths,
        false,
    )
}

fn resolve_include_path_inner(
    directive_filename: &str,
    including_file_uri_or_path: &str,
    search_paths: &[PathBuf],
    known_paths: Option<&HashSet<String>>,
    virtual_fallback: bool,
) -> Option<PathBuf> {
    if directive_filename.is_empty() {
        return None;
    }
    let empty = HashSet::new();
    let known = known_paths.unwrap_or(&empty);
    let normalized = normalize_separators(directive_filename);
    let candidate_rel = PathBuf::from(&normalized);

    if is_abs_path(&candidate_rel) {
        return if matches_candidate(&candidate_rel, known) {
            Some(make_absolute(&candidate_rel))
        } else {
            None
        };
    }

    let including_path = uri_to_path(including_file_uri_or_path);
    let including_dir = if has_suffix(&including_path) || including_path.is_file() {
        including_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(including_path)
    } else {
        including_path
    };

    let sibling = including_dir.join(&candidate_rel);
    if matches_candidate(&sibling, known) {
        return Some(make_absolute(&sibling));
    }

    for sp in search_paths {
        let candidate = sp.join(&candidate_rel);
        if matches_candidate(&candidate, known) {
            return Some(make_absolute(&candidate));
        }
    }

    if !virtual_fallback {
        return None;
    }
    if matches_known(&candidate_rel, known) {
        return Some(make_absolute(&candidate_rel));
    }
    match_unique_known_relative_path(&candidate_rel, known)
}

/// Resolve a companion name as written, then `name + extra_suffixes` when it has no extension.
pub fn resolve_companion_path(
    name: &str,
    including_file_uri_or_path: &str,
    search_paths: &[PathBuf],
    known_paths: Option<&HashSet<String>>,
    extra_suffixes: &[&str],
) -> Option<PathBuf> {
    if let Some(path) =
        resolve_include_path(name, including_file_uri_or_path, search_paths, known_paths)
    {
        return Some(path);
    }
    if Path::new(name).extension().is_some() {
        return None;
    }
    for suffix in extra_suffixes {
        let candidate = format!("{name}{suffix}");
        if let Some(path) = resolve_include_path(
            &candidate,
            including_file_uri_or_path,
            search_paths,
            known_paths,
        ) {
            return Some(path);
        }
    }
    None
}

pub(super) fn source_candidates<'a>(
    including: &'a str,
    name: &'a Path,
    paths: &'a [PathBuf],
) -> impl Iterator<Item = PathBuf> + 'a {
    let absolute = name.is_absolute();
    let first = if absolute {
        Some(name.to_path_buf())
    } else {
        Path::new(including).parent().map(|dir| dir.join(name))
    };
    let search = if absolute { &[][..] } else { paths };
    first
        .into_iter()
        .chain(search.iter().map(move |dir| dir.join(name)))
}

pub(super) fn file_candidates_match(including: &str, name: &Path) -> bool {
    has_suffix(Path::new(including)) && name.is_absolute() == is_abs_path(name)
}

/// Keep the observation path when it selected a different physical path.
/// A junction can change targets without either target changing its bytes.
#[derive(Clone, Default)]
pub(super) struct Candidates {
    pub keys: HashSet<String>,
    pub aliases: BTreeMap<String, String>,
}

impl Candidates {
    fn record(&mut self, path: &Path, resolved: &Path, key: String) {
        if path.as_os_str() != resolved.as_os_str() {
            let spelling = normcase(&absolute_fallback(path));
            if spelling != key {
                // Keep the first observation so a retarget during a walk
                // cannot relabel earlier results with the last target.
                self.aliases.entry(spelling).or_insert_with(|| key.clone());
            }
        }
        self.keys.insert(key);
    }

    pub(super) fn observe(&mut self, path: &Path) -> PathBuf {
        let resolved = make_absolute(path);
        self.record(path, &resolved, normcase(&resolved));
        resolved
    }
}

pub(super) fn aliases_current(aliases: &BTreeMap<String, String>) -> bool {
    aliases.iter().all(|(path, target)| {
        !crate::engine::control::cancelled()
            && file_identity(Path::new(path)).as_ref() == Some(target)
    })
}

/// Observe the key once for both resolution and invalidation. A failed
/// lookup can still name an unsaved document. Only definite absence rules
/// out a regular file without a separate metadata query.
pub(super) fn resolve_and_record(
    path: &Path,
    guards: &mut Candidates,
    known: impl Fn(&str) -> bool,
) -> Option<PathBuf> {
    let (absolute, missing) = match candidate_identity(path) {
        Ok(found) => (found, false),
        Err(error) => (
            absolute_fallback(path),
            matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ),
        ),
    };
    let key = normcase(&absolute);
    let matched = (!missing && path.is_file())
        || known(&key)
        || (absolute.as_os_str() != path.as_os_str() && known(&normcase(path)));
    guards.record(path, &absolute, key);
    matched.then_some(absolute)
}

fn matches_candidate(p: &Path, known: &HashSet<String>) -> bool {
    // A directory with the right name is not a Dynare include target.
    if p.is_file() {
        return true;
    }
    known_contains(known, p)
}

fn matches_known(p: &Path, known: &HashSet<String>) -> bool {
    known_contains(known, p)
}

fn known_contains(known: &HashSet<String>, p: &Path) -> bool {
    let key = path_key(p);
    if known.contains(&key) {
        return true;
    }
    known.contains(&normcase(p))
}

fn match_unique_known_relative_path(p: &Path, known: &HashSet<String>) -> Option<PathBuf> {
    let target_parts = path_parts(p);
    if target_parts.is_empty() {
        return None;
    }
    let mut matches: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    for entry in known {
        let known_path = uri_to_path(entry);
        if known_path.is_file() {
            continue;
        }
        let known_parts = path_parts(&known_path);
        if known_parts.len() < target_parts.len() {
            continue;
        }
        let suffix = &known_parts[known_parts.len() - target_parts.len()..];
        if !parts_equal(suffix, &target_parts) {
            continue;
        }
        let resolved = make_absolute(&known_path);
        let key = path_key(&resolved);
        if seen.insert(key) {
            matches.push(resolved);
        }
    }
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

fn parts_equal(left: &[String], right: &[String]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    if cfg!(windows) {
        left.iter()
            .zip(right)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    } else {
        left == right
    }
}

fn path_parts(p: &Path) -> Vec<String> {
    p.iter().map(|s| s.to_string_lossy().into_owned()).collect()
}

fn is_abs_path(p: &Path) -> bool {
    if p.is_absolute() {
        return true;
    }
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'/' || b[2] == b'\\')
}

fn has_suffix(p: &Path) -> bool {
    p.extension().is_some()
}

fn candidate_identity(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(test)]
    CANDIDATE_LOOKUPS.with(|count| count.set(count.get() + 1));
    std::fs::canonicalize(path).map(strip_verbatim)
}

pub(crate) fn make_absolute(path: &Path) -> PathBuf {
    if let Ok(canonical) = candidate_identity(path) {
        return canonical;
    }
    absolute_fallback(path)
}

fn absolute_fallback(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

fn normcase(path: &Path) -> String {
    let s = path.to_string_lossy();
    if cfg!(windows) {
        s.replace('/', "\\").to_lowercase()
    } else {
        s.into_owned()
    }
}

fn strip_file_netloc(after_scheme: &str) -> String {
    if let Some(rest) = after_scheme.strip_prefix("//") {
        if rest.starts_with('/') {
            return rest.to_string();
        }
        if let Some(slash) = rest.find('/') {
            let (netloc, path) = rest.split_at(slash);
            if netloc.is_empty() || netloc.eq_ignore_ascii_case("localhost") {
                return path.to_string();
            }
            return format!("//{netloc}{path}");
        }
        return rest.to_string();
    }
    after_scheme.to_string()
}

fn strip_windows_drive_slash(path: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        path[1..].to_string()
    } else {
        path.to_string()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // When a missing file appears, canonicalization can collapse a previously
    // literal ".." in both a file URI and a native path. Retry the projection
    // against the new identity, even across nested reads.
    #[test]
    fn new_file_changes_are_visible_before_and_after_a_path_read() {
        let dir = std::env::temp_dir().join(format!("dygnosis path read {}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for (i, name) in ["first.mod", "λ % #.mod"].iter().enumerate() {
            let target = dir.join(name);
            let alias = dir.join("sub").join("..").join(name);
            let query = if i == 0 {
                alias.to_string_lossy().into_owned()
            } else {
                tower_lsp::lsp_types::Url::from_file_path(&alias)
                    .unwrap()
                    .to_string()
            };
            let missing = normalize_uri(&query);
            let result = with_verified_keys(|| {
                let before = normalize_uri(&query);
                if !target.exists() {
                    std::fs::write(&target, "var y;").unwrap();
                }
                let nested = with_verified_keys(|| normalize_uri(&query));
                (before, nested)
            });
            let current = normalize_uri(&query);
            assert_ne!(missing, current);
            assert_eq!(result, (current.clone(), current));
            // A consuming capture cannot retry. A disappearing alias must
            // discard the first result and run only its refusal path.
            let captured = read_verified_keys(
                || {
                    let key = normalize_uri(&query);
                    std::fs::remove_file(&target).unwrap();
                    Some(key)
                },
                |_| None,
            );
            assert!(captured.is_none());
            assert_eq!(normalize_uri(&query), missing);

            // A synchronous edit can share its URI observation. Native
            // paths, nested proofs and subsequent edits must see changes.
            let uri = tower_lsp::lsp_types::Url::from_file_path(&alias).unwrap();
            let native = alias.to_str().unwrap();
            {
                let _editor = observe_editor_uris();
                assert_eq!(normalize_uri(uri.as_str()), missing);
                assert_eq!(normalize_uri(native), missing);
                std::fs::write(&target, "var x;").unwrap();
                let present = path_key(&target);
                assert_eq!(normalize_uri(native), present);
                assert_eq!(with_verified_keys(|| normalize_uri(uri.as_str())), present);
                assert_eq!(normalize_uri(uri.as_str()), missing);
            }
            let _editor = observe_editor_uris();
            assert_eq!(normalize_uri(uri.as_str()), path_key(&target));
            std::fs::remove_file(&target).unwrap();
        }
        std::fs::remove_dir(dir.join("sub")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
