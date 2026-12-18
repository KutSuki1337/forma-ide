//! Strict local observation: capability-relative walks, no index stat cache,
//! no ignore/filter interpretation, no reads of extra worktree file bodies.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use cap_std::fs::{Dir, Metadata};

use super::{
    ensure_local, open_checked, read_regular, reparse, Budget, Check, Inventory, LocalPaths,
    Reason, Stamp, SwitchWorktree, MAX_PATH_DEPTH,
};

const MAX_WALK_ENTRIES: usize = 4096;

pub(super) struct Selection<'a> {
    pub(super) local: &'a LocalPaths,
    pub(super) root: &'a Path,
    pub(super) root_dir: &'a Dir,
}

#[derive(Default, Eq, PartialEq)]
pub(super) struct Walk {
    // These private observations are transient and never emitted as file names.
    observations: BTreeMap<PathBuf, Option<Stamp>>,
    seen: BTreeSet<String>,
    reasons: BTreeSet<Reason>,
    changed: Option<usize>,
    extra: usize,
}

impl Walk {
    pub(super) fn reasons(&self) -> &BTreeSet<Reason> {
        &self.reasons
    }

    pub(super) fn report(&self) -> SwitchWorktree {
        SwitchWorktree {
            tracked_changes: if self.reasons.is_empty() {
                self.changed
            } else {
                None
            },
            extra_roots: Some(self.extra),
        }
    }
}

type Blobs = BTreeMap<String, Vec<u8>>;

impl Selection<'_> {
    pub(super) fn scan(
        &self,
        budget: &Budget,
        files: &Inventory,
        blobs: Option<&Blobs>,
    ) -> Check<Walk> {
        let prefixes: BTreeSet<&str> = files
            .paths
            .iter()
            .flat_map(|name| name.match_indices('/').map(|(i, _)| &name[..i]))
            .collect();
        let mut walk = Walk {
            changed: blobs.map(|_| 0),
            ..Walk::default()
        };
        let context = Context {
            budget,
            files,
            blobs,
            prefixes,
        };
        self.scan_dir(&context, self.root_dir, Path::new(""), "", 0, &mut walk)?;
        if let Some(count) = &mut walk.changed {
            *count += files
                .files
                .keys()
                .filter(|name| !walk.seen.contains(*name))
                .count();
        }
        Ok(walk)
    }

    fn scan_dir(
        &self,
        context: &Context<'_>,
        dir: &Dir,
        relative: &Path,
        prefix: &str,
        depth: usize,
        walk: &mut Walk,
    ) -> Check<()> {
        if depth > MAX_PATH_DEPTH {
            return Err(Reason::ResourceLimit);
        }
        let entries = dir.entries().map_err(|_| Reason::NonOrdinaryEntry)?;
        for entry in entries {
            context.budget.remaining()?;
            if walk.observations.len() >= MAX_WALK_ENTRIES {
                return Err(Reason::ResourceLimit);
            }
            let entry = entry.map_err(|_| Reason::NonOrdinaryEntry)?;
            let name = entry.file_name();
            if depth == 0 && name == OsStr::new(".git") {
                continue;
            }
            let relative = relative.join(&name);
            // Observe unknown names without statting them: a mount or link
            // rooted at an extra path is not a request to inspect that path.
            walk.observations.insert(relative.clone(), None);
            let spelling = name.to_str();
            if spelling.is_some_and(|name| name.eq_ignore_ascii_case(".gitattributes")) {
                walk.reasons.insert(Reason::ContentRules);
                continue;
            }
            if spelling.is_some_and(|name| name.eq_ignore_ascii_case(".gitmodules")) {
                walk.reasons.insert(Reason::Submodule);
                continue;
            }
            if spelling.is_some_and(|name| name.eq_ignore_ascii_case(".git")) {
                walk.reasons.insert(Reason::ExternalWorktree);
                walk.extra += 1;
                continue;
            }
            let Some(name) = spelling else {
                walk.extra += 1;
                continue;
            };
            let exact = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if !context.prefixes.contains(exact.as_str()) && !context.files.paths.contains(&exact) {
                walk.extra += 1;
                continue;
            }
            let full = self.root.join(&relative);
            if ensure_local(self.local, &full).is_err() {
                walk.reasons.insert(Reason::NonOrdinaryEntry);
                continue;
            }
            let meta = dir
                .symlink_metadata(name)
                .map_err(|_| Reason::ChangedDuringPreview)?;
            walk.observations
                .insert(relative.clone(), Some(Stamp::new(&meta)?));
            if context.prefixes.contains(exact.as_str())
                && meta.file_type().is_dir()
                && !reparse(&meta)
            {
                let next = open_checked(self.local, dir, &full)?;
                self.scan_dir(context, &next, &relative, &exact, depth + 1, walk)?;
            } else if context.files.paths.contains(&exact) {
                if let (Some(count), Some(blobs), Some(indexed)) = (
                    &mut walk.changed,
                    context.blobs,
                    context.files.files.get(&exact),
                ) {
                    walk.seen.insert(exact);
                    let expected = blobs.get(&indexed.oid).ok_or(Reason::HistoryUnverified)?;
                    if !meta.file_type().is_file()
                        || reparse(&meta)
                        || meta.len() != expected.len() as u64
                        || executable(&meta) != indexed.executable
                    {
                        *count += 1;
                        continue;
                    }
                    let bytes = read_regular(self.local, dir, &full, expected.len())?
                        .ok_or(Reason::ChangedDuringPreview)?;
                    if bytes != *expected {
                        *count += 1
                    }
                }
            } else {
                // A tracked directory prefix occupied by a non-directory.
                walk.extra += 1;
            }
        }
        Ok(())
    }
}

struct Context<'a> {
    budget: &'a Budget,
    files: &'a Inventory,
    blobs: Option<&'a Blobs>,
    prefixes: BTreeSet<&'a str>,
}

#[cfg(unix)]
fn executable(meta: &Metadata) -> bool {
    use cap_std::fs::MetadataExt;
    meta.mode() & 0o100 != 0
}

#[cfg(not(unix))]
fn executable(_: &Metadata) -> bool {
    false
}
