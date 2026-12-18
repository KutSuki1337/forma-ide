//! Exact-path index plumbing. In contrast to porcelain add/restore
//! pathspecs, update-index cannot accidentally expand a directory selection
//! into a recursive change. Working-tree content is never written here.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path};

use super::hooks::{WriteHookProfile, INDEX_HOOKS};
use super::{
    complete, execute, failed, input_error, parse, run, CommandSpec, GitPath, GitRepo, MAX_PATH,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexChange {
    pub path: GitPath,
    /// True if the selected path's stage-zero mode/blob changed.
    pub changed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Blob {
    pub(super) mode: String,
    pub(super) oid: String,
}

pub(super) struct Selection {
    pub(super) argument: OsString,
    pub(super) bytes: Vec<u8>,
    pub(super) existing: bool,
}

impl GitRepo {
    /// Stage exactly one relative regular file or tracked deletion. Rejects
    /// ignored files and configured content filters (including Git LFS),
    /// directory-wide/glob semantics, symlinks, and unresolved merge entries.
    pub fn stage(&self, selected: impl AsRef<Path>) -> io::Result<IndexChange> {
        let file = Selection::new(&self.root, selected.as_ref())?;
        self.require_modern_git()?;
        self.require_no_hooks(INDEX_HOOKS)?;
        let command = self.read_command_for_verified_git()?;
        let before = self.index_file(&file)?;
        if file.existing {
            if before.is_none() {
                self.require_not_ignored(&file)?;
            }
            self.require_no_filter(&file)?;
        } else if before.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "selected file is not tracked and does not exist",
            ));
        }
        // update-index reads exactly one filesystem path and refuses a
        // directory. Repo-specific clean/smudge/process are disabled by the
        // prepared command, in addition to the selected-path attribute check.
        let hook_profile = WriteHookProfile::new(self)?;
        self.require_no_hooks(INDEX_HOOKS)?;
        let command = hook_profile
            .command(command)
            .args(["update-index", "--add", "--remove", "--"])
            .arg(&file.argument);
        execute(&command, "stage selected path")?;
        self.index_change(file, before)
    }

    /// Restore the selected path's index metadata from HEAD without touching
    /// the worktree. On an unborn branch or a path absent from HEAD, remove
    /// that single index entry. Does not stage or unstage a whole rename pair.
    pub fn unstage(&self, selected: impl AsRef<Path>) -> io::Result<IndexChange> {
        let file = Selection::new(&self.root, selected.as_ref())?;
        self.require_modern_git()?;
        self.require_no_hooks(INDEX_HOOKS)?;
        let before = self.index_file(&file)?;
        let basis = self.head_file(&file)?;
        if before == basis {
            return Ok(IndexChange {
                path: GitPath(file.bytes),
                changed: false,
            });
        }
        let hook_profile = WriteHookProfile::new(self)?;
        self.require_no_hooks(INDEX_HOOKS)?;
        let command = hook_profile.command(self.base()).arg("update-index");
        let command = if let Some(basis) = basis {
            // Space-separated --cacheinfo form keeps commas in filenames
            // literal and consumes the following exact path as one argument.
            command
                .args(["--add", "--cacheinfo"])
                .arg(basis.mode)
                .arg(basis.oid)
                .arg(&file.argument)
        } else {
            command.args(["--force-remove", "--"]).arg(&file.argument)
        };
        execute(&command, "unstage selected path")?;
        self.index_change(file, before)
    }

    fn index_change(&self, file: Selection, before: Option<Blob>) -> io::Result<IndexChange> {
        let after = self.index_file(&file)?;
        Ok(IndexChange {
            path: GitPath(file.bytes),
            changed: before != after,
        })
    }

    fn require_not_ignored(&self, file: &Selection) -> io::Result<()> {
        // check-ignore consumes pathnames, not wildcard pathspecs, and
        // rejects Git's literal pathspec magic. Prefix ./ so a real leading
        // colon in the selected path is never interpreted as magic.
        let mut pathname = OsString::from("./");
        pathname.push(&file.argument);
        let command = self
            .base_pathnames()
            .args(["check-ignore", "--no-index", "--quiet", "--"])
            .arg(pathname);
        let result = complete(run(&command)?)?;
        match result.exit_code {
            Some(0) => Err(input_error(
                "selected file is ignored; forced staging is not supported",
            )),
            Some(1) if result.stdout.is_empty() && result.stderr.is_empty() => Ok(()),
            _ => Err(failed("check ignored path", &result)),
        }
    }

    fn require_no_filter(&self, file: &Selection) -> io::Result<()> {
        let command = self
            .base()
            .args(["check-attr", "-z", "filter", "--"])
            .arg(&file.argument);
        let out = execute(&command, "check selected file filters")?;
        let record: Vec<_> = parse::fields(&out)?.collect();
        match record.as_slice() {
            [path, b"filter", b"unspecified" | b"unset"] if *path == file.bytes => Ok(()),
            [path, b"filter", _] if *path == file.bytes => Err(input_error(
                "selected file has a content filter; use trusted external Git to stage it",
            )),
            _ => Err(malformed()),
        }
    }

    fn index_file(&self, file: &Selection) -> io::Result<Option<Blob>> {
        self.index_file_from(file, self.base())
    }

    pub(super) fn index_file_from(
        &self,
        file: &Selection,
        command: CommandSpec,
    ) -> io::Result<Option<Blob>> {
        let command = command
            .args(["ls-files", "--stage", "--full-name", "-z", "--"])
            .arg(&file.argument);
        let out = execute(&command, "read selected index entry")?;
        let mut records = parse::fields(&out)?;
        let Some(record) = records.next() else {
            return Ok(None);
        };
        let (header, path) = record_parts(record)?;
        if path != file.bytes {
            return Err(input_error(
                "select an exact file path, not a directory or a path with different casing",
            ));
        }
        let tokens: Vec<_> = header.split(|b| *b == b' ').collect();
        let [mode, oid, stage] = tokens.as_slice() else {
            return Err(malformed());
        };
        if *stage != b"0" || records.next().is_some() {
            return Err(input_error(
                "resolve the selected merge conflict before using this index operation",
            ));
        }
        Ok(Some(blob(mode, oid)?))
    }

    fn head_file(&self, file: &Selection) -> io::Result<Option<Blob>> {
        let Some(head) = self.head_oid()? else {
            return Ok(None);
        };
        self.head_file_at(file, &head)
    }

    pub(super) fn head_file_at(&self, file: &Selection, head: &str) -> io::Result<Option<Blob>> {
        let command = self
            .base()
            .args(["ls-tree", "--full-tree", "-z"])
            .arg(head)
            .arg("--")
            .arg(&file.argument);
        let out = execute(&command, "read selected HEAD entry")?;
        let mut records = parse::fields(&out)?;
        let Some(record) = records.next() else {
            return Ok(None);
        };
        let (header, path) = record_parts(record)?;
        if path != file.bytes || records.next().is_some() {
            return Err(malformed());
        }
        let tokens: Vec<_> = header.split(|b| *b == b' ').collect();
        let [mode, b"blob", oid] = tokens.as_slice() else {
            return Err(input_error("selected HEAD entry is not an ordinary file"));
        };
        Ok(Some(blob(mode, oid)?))
    }
}

fn blob(mode: &[u8], oid: &[u8]) -> io::Result<Blob> {
    let mode = match mode {
        b"100644" => "100644",
        b"100755" => "100755",
        _ => return Err(input_error("selected entry is not an ordinary file")),
    };
    Ok(Blob {
        mode: mode.to_owned(),
        oid: parse::object_id(oid)?,
    })
}

fn record_parts(record: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let tab = record
        .iter()
        .position(|&b| b == b'\t')
        .ok_or_else(malformed)?;
    Ok((&record[..tab], &record[tab + 1..]))
}

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed Git index metadata for selected path",
    )
}

impl Selection {
    pub(super) fn new(root: &Path, selected: &Path) -> io::Result<Self> {
        let mut argument = OsString::new();
        let mut actual = root.to_path_buf();
        let mut components = selected.components().peekable();
        let mut existing = true;
        while let Some(part) = components.next() {
            let Component::Normal(name) = part else {
                return Err(input_error(
                    "select a relative file inside the worktree, without parent or root components",
                ));
            };
            if name.eq_ignore_ascii_case(".git") || name.as_encoded_bytes().contains(&0) {
                return Err(input_error(
                    "Git metadata and invalid file paths cannot be staged",
                ));
            }
            #[cfg(windows)]
            if name.as_encoded_bytes().contains(&b':')
                || name.as_encoded_bytes().ends_with(b" ")
                || name.as_encoded_bytes().ends_with(b".")
            {
                return Err(input_error(
                    "select a normal Windows filename, not a device/data-stream path",
                ));
            }
            if !argument.is_empty() {
                argument.push("/");
            }
            argument.push(name);
            actual.push(name);
            match std::fs::symlink_metadata(&actual) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(input_error(
                        "symlink paths are not supported for index changes",
                    ))
                }
                Ok(meta) if components.peek().is_some() && !meta.is_dir() => {
                    return Err(input_error("selected file has a non-directory parent"))
                }
                Ok(meta) if components.peek().is_none() && !meta.is_file() => {
                    return Err(input_error(
                        "select one regular file, not a directory or device",
                    ))
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => existing = false,
                Err(e) => return Err(e),
            }
        }
        let bytes = git_path_bytes(&argument)?;
        if bytes.is_empty() || bytes.len() > MAX_PATH {
            return Err(input_error("selected file path is empty or too long"));
        }
        Ok(Self {
            argument,
            bytes,
            existing,
        })
    }
}

fn git_path_bytes(name: &OsStr) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(name.as_bytes().to_vec())
    }
    #[cfg(windows)]
    {
        Ok(name
            .to_str()
            .ok_or_else(|| input_error("Git for Windows requires a Unicode filename"))?
            .as_bytes()
            .to_vec())
    }
}
