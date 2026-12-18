//! Installed companion tools are fixed siblings, never chosen via PATH,
//! project files, or a request parameter. On Unix both file and directory
//! must be writable only by the installation owner.
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub enum Sidecar {
    Language,
    Catalog,
    Search,
}
impl Sidecar {
    fn name(self) -> &'static str {
        match self {
            Self::Language => "forma-lang",
            Self::Catalog => "forma-db",
            Self::Search => "forma-search",
        }
    }
    pub fn installed(self) -> Option<PathBuf> {
        self.at(&std::env::current_exe().ok()?)
    }
    pub fn at(self, executable: &Path) -> Option<PathBuf> {
        let executable = executable.canonicalize().ok()?;
        let dir = executable.parent()?;
        let worker = dir.join(format!("{}{}", self.name(), std::env::consts::EXE_SUFFIX));
        let info = std::fs::symlink_metadata(&worker).ok()?;
        if !info.file_type().is_file() || worker.canonicalize().ok()?.parent() != Some(dir) {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = std::fs::metadata(&executable).ok()?.uid();
            let parent = std::fs::metadata(dir).ok()?;
            if info.uid() != owner
                || info.mode() & 0o111 == 0
                || info.mode() & 0o022 != 0
                || parent.mode() & 0o022 != 0
                || parent.uid() != owner
            {
                return None;
            }
        }
        Some(worker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_an_installed_sibling_not_a_project_file() {
        let d = tempfile::tempdir().unwrap();
        let app = d.path().join("ide");
        let project = d.path().join("project");
        std::fs::write(&app, b"synthetic app").unwrap();
        std::fs::create_dir(&project).unwrap();
        let name = format!("forma-db{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(project.join(&name), b"not an installed binary").unwrap();
        assert_eq!(Sidecar::Catalog.at(&app), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            let helper = d.path().join(&name);
            symlink(project.join(&name), &helper).unwrap();
            assert_eq!(Sidecar::Catalog.at(&app), None);
            std::fs::remove_file(&helper).unwrap();
            std::fs::write(&helper, b"test fixture; never executed").unwrap();
            // tempfile policy may leave directory searchable by group/other,
            // but permissions must never allow them to replace a sidecar.
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                Sidecar::Catalog.at(&app),
                Some(d.path().canonicalize().unwrap().join(&name))
            );
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o775)).unwrap();
            assert_eq!(Sidecar::Catalog.at(&app), None);
        }
    }
}
