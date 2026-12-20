//! Temporary model folders shared by real LSP and MCP process tests.
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

pub(super) struct Files(pub(super) PathBuf);
impl Files {
    pub(super) fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "dygnosis-workspace-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
    pub(super) fn write(&self, name: &str, text: &str) {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    #[cfg(any(unix, windows))]
    pub(super) fn link_dir(&self, name: &str, target: &str) {
        let link = self.0.join(name);
        let target = self.0.join(target);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // Junctions don't require symbolic-link privilege. Both ends
            // belong to this fixture and are removed with it.
            let result = std::process::Command::new("cmd.exe")
                .creation_flags(0x08000000)
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        if let Ok(path) = self.0.canonicalize() {
            let temp = std::env::temp_dir().canonicalize().unwrap();
            assert!(path.starts_with(&temp) && path != temp);
            let _ = fs::remove_dir_all(path);
        }
    }
}
