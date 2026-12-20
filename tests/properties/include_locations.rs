//! The same missing directive must point at the final written include in
//! both protocols, even when its parent has a different newline convention.

use std::collections::BTreeMap;

pub(super) struct MissingInclude {
    pub root: String,
    pub files: BTreeMap<String, String>,
    pub owner: String,
    pub directive: String,
    pub line: usize,
}

pub(super) fn cases() -> Vec<MissingInclude> {
    let mut cases = Vec::new();
    for ending in ["\n", "\r\n", "\r"] {
        for missing in ["absent.inc", "calibration λ 🚀.inc"] {
            for depth in [1, 2, 4] {
                let id = cases.len();
                let root = format!("root{id}.mod");
                let path = |n| format!("parts{id}/level{n}.inc");
                let mut files = BTreeMap::from([(
                    root.clone(),
                    format!("@#include \"{}\"\nvar y; model; y=0; end;\n", path(0)),
                )]);
                for n in 1..depth {
                    files.insert(path(n - 1), format!("@#include \"level{n}.inc\"\n"));
                }
                let line = depth - 1;
                let owner = path(line);
                let directive = format!("@#include \"{missing}\"");
                let prefix = format!("// Calibration λ 🚀{ending}").repeat(line);
                files.insert(owner.clone(), format!("{prefix}{directive}{ending}"));
                cases.push(MissingInclude {
                    root,
                    files,
                    owner,
                    directive,
                    line,
                });
            }
        }
    }
    cases
}
