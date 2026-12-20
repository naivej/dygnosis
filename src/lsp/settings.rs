//! LSP configuration snapshots. Presentation never changes shared analysis.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use tower_lsp::lsp_types::{Url, WorkspaceFolder};

use crate::engine::macro_work::MacroWorkLimit;
use crate::engine::workspace::include_resolver::{normalize_uri, path_key};

pub const CONFIGURATION_SCHEMA_VERSION: u32 = 1;
pub const MODEL_INFO_SCHEMA_VERSION: u32 = 1;

pub(super) struct SettingsChange {
    pub analysis: bool,
    pub hints: bool,
}

const OUTLINE_SECTIONS: &[&str] = &[
    "declarations",
    "blocks",
    "commands",
    "dimensions",
    "equations",
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NameDetails {
    pub long_name: bool,
    pub tex: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OutlinePreferences {
    pub sections: Vec<String>,
    pub equation_numbers: bool,
    pub activity: OutlineActivity,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutlineActivity {
    #[default]
    Both,
    Active,
    Inactive,
}

impl OutlineActivity {
    pub(crate) fn includes(
        self,
        state: crate::engine::analysis_configuration::SourceAvailability,
    ) -> bool {
        use crate::engine::analysis_configuration::SourceAvailability;
        !matches!(
            (self, state),
            (Self::Active, SourceAvailability::Inactive)
                | (Self::Inactive, SourceAvailability::Active)
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PresentationSettings {
    pub name_details: NameDetails,
    pub outline: OutlinePreferences,
    pub parameter_value_hints: bool,
    pub split_statements: bool,
    pub align_assignments: bool,
}

impl Default for PresentationSettings {
    fn default() -> Self {
        Self {
            name_details: NameDetails {
                long_name: true,
                tex: true,
            },
            outline: OutlinePreferences {
                sections: OUTLINE_SECTIONS.iter().map(|s| (*s).to_owned()).collect(),
                equation_numbers: true,
                activity: OutlineActivity::Both,
            },
            parameter_value_hints: true,
            split_statements: false,
            align_assignments: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ResourceSettings {
    pub macro_work_limit: MacroWorkLimit,
    pub search_paths: Vec<PathBuf>,
    pub presentation: PresentationSettings,
    pub workspace_exclude_paths: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct SettingsStore {
    pub folders: Vec<WorkspaceFolder>,
    loose: ResourceSettings,
    folder_settings: HashMap<String, ResourceSettings>,
    pub workspace_diagnostics: bool,
}

impl Default for SettingsStore {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            loose: ResourceSettings::default(),
            folder_settings: HashMap::new(),
            workspace_diagnostics: true,
        }
    }
}

impl SettingsStore {
    pub(super) fn analysis_changed(
        &self,
        previous: &Self,
        uri: &Url,
        paths_selected: bool,
    ) -> bool {
        let current = self.resolve(uri);
        let previous = previous.resolve(uri);
        current.macro_work_limit != previous.macro_work_limit
            || !paths_selected && current.search_paths != previous.search_paths
    }

    pub(super) fn discovery_changed(&self, previous: &Self) -> bool {
        self.workspace_diagnostics != previous.workspace_diagnostics
            || self.folders != previous.folders
            || self.folders.iter().any(|folder| {
                self.resolve(&folder.uri).workspace_exclude_paths
                    != previous.resolve(&folder.uri).workspace_exclude_paths
            })
    }

    pub fn set_folders(&mut self, folders: Vec<WorkspaceFolder>) {
        self.folders = folders;
        self.folders
            .sort_by(|a, b| a.uri.as_str().cmp(b.uri.as_str()));
        self.folders.dedup_by(|a, b| a.uri == b.uri);
    }

    pub fn change_folders(&mut self, added: Vec<WorkspaceFolder>, removed: Vec<WorkspaceFolder>) {
        for folder in removed {
            self.folders.retain(|item| item.uri != folder.uri);
            self.folder_settings
                .remove(&normalize_uri(folder.uri.as_str()));
        }
        let mut folders = std::mem::take(&mut self.folders);
        folders.extend(added);
        self.set_folders(folders);
    }

    /// Complete snapshots replace all values; partial notifications update loose settings.
    pub fn apply(&mut self, value: &Value) -> Vec<String> {
        let value = value.get("dynare").unwrap_or(value);
        let Some(object) = value.as_object() else {
            return Vec::new();
        };
        let mut explanations = Vec::new();
        if let Some(snapshot) = object.get("configuration") {
            if snapshot.get("schemaVersion").and_then(Value::as_u64)
                != Some(u64::from(CONFIGURATION_SCHEMA_VERSION))
            {
                return vec!["Unsupported dynare.configuration schemaVersion; keep the current settings and use schemaVersion 1.".to_owned()];
            }
            let mut loose = ResourceSettings::default();
            read_settings(
                snapshot.get("loose").unwrap_or(&Value::Null),
                &mut loose,
                &mut explanations,
            );
            let mut settings = HashMap::new();
            if let Some(folders) = snapshot.get("folders").and_then(Value::as_array) {
                for folder in folders {
                    let Some(uri) = folder
                        .get("uri")
                        .and_then(Value::as_str)
                        .and_then(|s| Url::parse(s).ok())
                        .filter(|u| u.scheme() == "file")
                    else {
                        explanations.push(
                            "Invalid dynare.configuration folder URI; ignore this folder entry."
                                .to_owned(),
                        );
                        continue;
                    };
                    let mut resource = ResourceSettings::default();
                    read_settings(
                        folder.get("settings").unwrap_or(&Value::Null),
                        &mut resource,
                        &mut explanations,
                    );
                    settings.insert(normalize_uri(uri.as_str()), resource);
                }
            } else {
                explanations.push(
                    "Invalid dynare.configuration folders; use loose-file defaults.".to_owned(),
                );
            }
            self.loose = loose;
            self.workspace_diagnostics = snapshot
                .get("loose")
                .and_then(|v| v.get("dynare").or(Some(v)))
                .and_then(|v| v.get("workspaceDiagnostics"))
                .map(|v| {
                    v.as_bool().unwrap_or_else(|| {
                        explanations
                            .push("Invalid dynare.workspaceDiagnostics; use true.".to_owned());
                        true
                    })
                })
                .unwrap_or(true);
            self.folder_settings = settings;
        } else {
            if let Some(value) = object.get("workspaceDiagnostics") {
                self.workspace_diagnostics = value.as_bool().unwrap_or_else(|| {
                    explanations.push("Invalid dynare.workspaceDiagnostics; use true.".to_owned());
                    true
                });
            }
            read_settings(value, &mut self.loose, &mut explanations);
            // The new window switch alone does not replace resource scopes.
            if object.len() != 1 || !object.contains_key("workspaceDiagnostics") {
                self.folder_settings.clear();
            }
        }
        explanations
    }

    pub fn resolve(&self, uri: &Url) -> ResourceSettings {
        if (self.folders.is_empty() || self.folder_settings.is_empty())
            && self.loose.search_paths.is_empty()
        {
            return self.loose.clone();
        }
        let document = uri.to_file_path().ok().map(|p| PathBuf::from(path_key(&p)));
        let folder = document.as_ref().and_then(|document| {
            self.folders
                .iter()
                .filter_map(|folder| {
                    let path = folder.uri.to_file_path().ok()?;
                    let path = PathBuf::from(path_key(&path));
                    document.starts_with(&path).then_some((path, folder))
                })
                .max_by_key(|(path, _)| path.components().count())
        });
        let mut settings = folder
            .as_ref()
            .and_then(|(_, folder)| {
                self.folder_settings
                    .get(&normalize_uri(folder.uri.as_str()))
            })
            .unwrap_or(&self.loose)
            .clone();
        let base = folder
            .as_ref()
            .map(|(path, _)| path.as_path())
            .or_else(|| document.as_deref().and_then(Path::parent));
        let mut paths = Vec::new();
        for path in settings.search_paths {
            let resolved = if path.is_absolute() {
                path
            } else if let Some(base) = base {
                base.join(path)
            } else {
                continue;
            };
            let resolved = PathBuf::from(path_key(&resolved));
            if !paths.contains(&resolved) {
                paths.push(resolved);
            }
        }
        settings.search_paths = paths;
        settings
    }
}

fn read_settings(value: &Value, settings: &mut ResourceSettings, explanations: &mut Vec<String>) {
    let value = value.get("dynare").unwrap_or(value);
    let Some(object) = value.as_object() else {
        return;
    };
    if let Some(raw) = object.get("workspaceExcludePaths") {
        settings.workspace_exclude_paths.clear();
        if let Some(items) = raw.as_array() {
            for item in items {
                if let Some(pattern) = item.as_str().filter(|s| !s.trim().is_empty()) {
                    if !settings
                        .workspace_exclude_paths
                        .iter()
                        .any(|s| s == pattern)
                    {
                        settings.workspace_exclude_paths.push(pattern.to_owned());
                    }
                } else {
                    explanations.push(
                        "Invalid dynare.workspaceExcludePaths entry; ignore this entry.".to_owned(),
                    );
                }
            }
        } else {
            explanations
                .push("Invalid dynare.workspaceExcludePaths; use no exclusions.".to_owned());
        }
    }
    if let Some(raw) = object.get("searchPaths") {
        settings.search_paths = read_paths(raw, explanations);
    }
    if let Some(raw) = object.get("macroWorkLimit") {
        settings.macro_work_limit = MacroWorkLimit::from_json(raw).unwrap_or_else(|| {
            explanations.push(format!("Invalid dynare.macroWorkLimit; use the default of {} work units. Choose a whole number from 1 to {}.", MacroWorkLimit::DEFAULT, MacroWorkLimit::MAX));
            MacroWorkLimit::default()
        });
    }
    if let Some(format) = object.get("format") {
        if !format.is_object() {
            explanations.push(
                "Invalid dynare.format; disable split statements and assignment alignment."
                    .to_owned(),
            );
            settings.presentation.split_statements = false;
            settings.presentation.align_assignments = false;
        }
        for (key, setting) in [
            (
                "splitStatements",
                &mut settings.presentation.split_statements,
            ),
            (
                "alignAssignments",
                &mut settings.presentation.align_assignments,
            ),
        ] {
            if let Some(raw) = format.get(key) {
                *setting = raw.as_bool().unwrap_or_else(|| {
                    explanations.push(format!("Invalid dynare.format.{key}; use false."));
                    false
                });
            }
        }
    }
    if let Some(details) = object.get("nameDetails") {
        if !details.is_object() {
            explanations.push("Invalid dynare.nameDetails; show long names and TeX.".to_owned());
            settings.presentation.name_details = PresentationSettings::default().name_details;
        }
        read_bool(
            details,
            "longName",
            &mut settings.presentation.name_details.long_name,
            explanations,
        );
        read_bool(
            details,
            "tex",
            &mut settings.presentation.name_details.tex,
            explanations,
        );
    }
    if let Some(outline) = object.get("outline") {
        if !outline.is_object() {
            explanations
                .push("Invalid dynare.outline; use all sections and equation numbers.".to_owned());
            settings.presentation.outline = PresentationSettings::default().outline;
        }
        read_bool(
            outline,
            "equationNumbers",
            &mut settings.presentation.outline.equation_numbers,
            explanations,
        );
        if let Some(raw) = outline.get("activity") {
            settings.presentation.outline.activity = match raw.as_str() {
                Some("both") => OutlineActivity::Both,
                Some("active") => OutlineActivity::Active,
                Some("inactive") => OutlineActivity::Inactive,
                _ => {
                    explanations.push(
                        "Invalid dynare.outline.activity; show both active and inactive source."
                            .to_owned(),
                    );
                    OutlineActivity::Both
                }
            };
        }
        if let Some(raw) = outline.get("sections") {
            let mut sections = Vec::new();
            if let Some(items) = raw.as_array() {
                for item in items {
                    if let Some(section) = item.as_str().filter(|s| OUTLINE_SECTIONS.contains(s)) {
                        if !sections.iter().any(|s| s == section) {
                            sections.push(section.to_owned());
                        }
                    } else {
                        explanations.push(
                            "Invalid dynare.outline.sections entry; ignore this entry.".to_owned(),
                        );
                    }
                }
            } else {
                explanations.push("Invalid dynare.outline.sections; use all sections.".to_owned());
                sections = PresentationSettings::default().outline.sections;
            }
            settings.presentation.outline.sections = sections;
        }
    }
    read_bool(
        value,
        "parameterValueHints",
        &mut settings.presentation.parameter_value_hints,
        explanations,
    );
}

fn read_bool(value: &Value, key: &str, setting: &mut bool, explanations: &mut Vec<String>) {
    if let Some(raw) = value.get(key) {
        *setting = raw.as_bool().unwrap_or_else(|| {
            explanations.push(format!("Invalid dynare {key}; use true."));
            true
        });
    }
}

fn read_paths(raw: &Value, explanations: &mut Vec<String>) -> Vec<PathBuf> {
    let Some(items) = raw.as_array() else {
        explanations.push("Invalid dynare.searchPaths; use no search paths.".to_owned());
        return Vec::new();
    };
    let mut paths = Vec::new();
    for item in items {
        if let Some(text) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let path = PathBuf::from(text);
            if !paths.contains(&path) {
                paths.push(path);
            }
        } else {
            explanations.push("Invalid dynare.searchPaths entry; ignore this entry.".to_owned());
        }
    }
    paths
}

#[cfg(test)]
mod formatting_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_follow_the_innermost_current_folder_across_snapshot_changes() {
        // An empty loose settings shortcut must not mask folder overrides,
        // keep a removed scope or resolve a relative path against the file.
        for name in ["nested", "with # and %", "目录 λ"] {
            let parent = std::env::temp_dir().join("dygnosis settings paths");
            let child = parent.join(name);
            let document = child.join("models").join("model.mod");
            let uri = Url::from_file_path(&document).unwrap();
            let folder = |path: &Path| WorkspaceFolder {
                uri: Url::from_directory_path(path).unwrap(),
                name: "folder".into(),
            };
            let mut store = SettingsStore::default();
            for include_paths in [false, true, false] {
                let paths = if include_paths {
                    vec!["shared", "shared"]
                } else {
                    vec![]
                };
                let warnings = store.apply(&json!({"configuration":{
                    "schemaVersion":1, "loose":{"searchPaths":paths},
                    "folders":[
                        {"uri":folder(&child).uri, "settings":{"format":{"splitStatements":true},"searchPaths":paths}},
                        {"uri":folder(&parent).uri, "settings":{"format":{"alignAssignments":true},"searchPaths":paths}}
                    ]
                }}));
                assert!(warnings.is_empty(), "{warnings:?}");
                for (folders, base, split, align) in [
                    (
                        vec![folder(&child), folder(&parent)],
                        child.as_path(),
                        true,
                        false,
                    ),
                    (vec![folder(&parent)], parent.as_path(), false, true),
                    (vec![], document.parent().unwrap(), false, false),
                    (
                        vec![folder(&parent), folder(&child)],
                        child.as_path(),
                        true,
                        false,
                    ),
                ] {
                    store.set_folders(folders);
                    let settings = store.resolve(&uri);
                    assert_eq!(settings.presentation.split_statements, split);
                    assert_eq!(settings.presentation.align_assignments, align);
                    let expected =
                        include_paths.then(|| PathBuf::from(path_key(&base.join("shared"))));
                    assert_eq!(settings.search_paths.as_slice(), expected.as_slice());
                }
            }
        }
    }

    #[test]
    fn formatting_preferences_resolve_and_invalid_values_default_off() {
        let mut store = SettingsStore::default();
        let uri = Url::parse("file:///model.mod").unwrap();
        assert!(!store.resolve(&uri).presentation.split_statements);
        assert!(!store.resolve(&uri).presentation.align_assignments);
        assert!(
            store
                .apply(&json!({"format": {"splitStatements": true, "alignAssignments": "bad"}}))
                .iter()
                .any(|message| message.contains("alignAssignments"))
        );
        let presentation = store.resolve(&uri).presentation;
        assert!(presentation.split_statements);
        assert!(!presentation.align_assignments);
    }
}
