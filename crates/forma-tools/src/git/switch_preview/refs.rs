//! Read exact ordinary loose and packed local refs without DWIM, reflogs,
//! replace refs, user configuration, or interpreting a linked-worktree path.

use std::collections::BTreeSet;
use std::ffi::OsStr;

use cap_std::fs::Dir;

use super::{
    hex, line, open_checked, optional_meta, read_regular, reference, BranchHead, Budget, Check,
    Origin, Reason, MAX_INDEX_BYTES,
};

const MAX_REF_BYTES: usize = 2048;
const MAX_PACKED_REFS: usize = 512 * 1024;
const MAX_REF_DIR_ENTRIES: usize = 2048;

#[derive(Eq, PartialEq)]
pub(super) enum Target {
    Oid(String),
    Missing,
    Unverified,
}

#[derive(Eq, PartialEq)]
pub(super) struct Anchors {
    pub(super) head: BranchHead,
    pub(super) target: Target,
    pub(super) index: Option<Vec<u8>>,
    pub(super) policy: BTreeSet<Reason>,
}

impl Origin<'_> {
    pub(super) fn marker(&self, name: &str) -> Check<bool> {
        optional_meta(&self.git, OsStr::new(name)).map(|meta| meta.is_some())
    }

    pub(super) fn linked(&self) -> Check<bool> {
        if !self.marker("worktrees")? {
            return Ok(false);
        }
        let Ok(dir) = open_checked(self.local, &self.git, &self.path.join("worktrees")) else {
            return Ok(true);
        };
        let mut entries = dir.entries().map_err(|_| Reason::ExternalWorktree)?;
        Ok(entries.next().is_some())
    }

    pub(super) fn anchors(&self, target: &str, budget: &Budget) -> Check<Anchors> {
        budget.remaining()?;
        let head = read_regular(
            self.local,
            &self.git,
            &self.path.join("HEAD"),
            MAX_REF_BYTES,
        )?
        .ok_or(Reason::RefUnverified)?;
        let packed = read_regular(
            self.local,
            &self.git,
            &self.path.join("packed-refs"),
            MAX_PACKED_REFS,
        )?;
        let lookup =
            |reference| self.resolve(reference, packed.as_deref().unwrap_or_default(), budget);
        let head = if let Some(raw) = line(&head).strip_prefix(b"ref: ") {
            let branch = reference(raw).map_err(|_| Reason::RefUnverified)?;
            if !raw.starts_with(b"refs/heads/") {
                return Err(Reason::RefUnverified);
            }
            let name = std::str::from_utf8(raw).map_err(|_| Reason::RefUnverified)?;
            match lookup(name)? {
                Target::Oid(oid) => BranchHead::Attached { branch, oid },
                Target::Missing => BranchHead::Unborn { branch },
                Target::Unverified => return Err(Reason::RefUnverified),
            }
        } else {
            let oid = read_oid(line(&head)).ok_or(Reason::RefUnverified)?;
            BranchHead::Detached { oid }
        };
        let target = match lookup(target) {
            Ok(target) => target,
            Err(Reason::RefUnverified | Reason::NonOrdinaryEntry) => Target::Unverified,
            Err(reason) => return Err(reason),
        };
        let index = read_regular(
            self.local,
            &self.git,
            &self.path.join("index"),
            MAX_INDEX_BYTES,
        )?;
        let policy = self.policy()?;
        Ok(Anchors {
            head,
            target,
            index,
            policy,
        })
    }

    fn resolve(&self, name: &str, packed: &[u8], budget: &Budget) -> Check<Target> {
        let mut parent = self.git.try_clone().map_err(|_| Reason::RefUnverified)?;
        let mut full = self.path.clone();
        let mut parts = name.split('/').peekable();
        let mut absent = false;
        let mut loose = None;
        while let Some(part) = parts.next() {
            budget.remaining()?;
            if !exact_child(&parent, part, budget)? {
                absent = true;
                break;
            }
            full.push(part);
            if parts.peek().is_some() {
                parent =
                    open_checked(self.local, &parent, &full).map_err(|_| Reason::RefUnverified)?;
            } else {
                loose = read_regular(self.local, &parent, &full, MAX_REF_BYTES)?;
            }
        }
        if let Some(bytes) = loose {
            // No symbolic expansion for a target or current local branch.
            if line(&bytes).starts_with(b"ref: ") {
                return Ok(Target::Unverified);
            }
            // Still inspect packed path casing, even if a loose ref overrides
            // the exact packed ref's OID (which is an ordinary Git state).
            packed_exact(packed, name)?;
            return Ok(read_oid(line(&bytes)).map_or(Target::Unverified, Target::Oid));
        }
        if !absent {
            return Err(Reason::ChangedDuringPreview);
        }
        Ok(packed_exact(packed, name)?.map_or(Target::Missing, Target::Oid))
    }

    fn policy(&self) -> Check<BTreeSet<Reason>> {
        let mut reasons = BTreeSet::new();
        if self.marker("commondir")? || self.marker("config.worktree")? || self.linked()? {
            reasons.insert(Reason::ExternalWorktree);
        }
        for marker in [
            "index.lock",
            "HEAD.lock",
            "packed-refs.lock",
            "MERGE_HEAD",
            "MERGE_AUTOSTASH",
            "REBASE_HEAD",
            "rebase-apply",
            "rebase-merge",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "sequencer",
        ] {
            if self.marker(marker)? {
                reasons.insert(Reason::OperationInProgress);
            }
        }
        if self.marker("modules")? {
            reasons.insert(Reason::Submodule);
        }
        if self.marker("info")? {
            if let Ok(info) = open_checked(self.local, &self.git, &self.path.join("info")) {
                if has(&info, "attributes")? {
                    reasons.insert(Reason::ContentRules);
                }
                if has(&info, "sparse-checkout")? {
                    reasons.insert(Reason::IndexUnverified);
                }
            } else {
                reasons.insert(Reason::RepositoryUnverified);
            }
        }
        if self.marker("hooks")? {
            if let Ok(hooks) = open_checked(self.local, &self.git, &self.path.join("hooks")) {
                for name in [
                    "post-checkout",
                    "post-index-change",
                    "reference-transaction",
                    "pre-auto-gc",
                ] {
                    if has(&hooks, name)? {
                        reasons.insert(Reason::ProjectHooks);
                    }
                }
            } else {
                reasons.insert(Reason::ProjectHooks);
            }
        }
        // Older Git can touch the real companion when processing an index.
        // Such companions are not copied; refuse the layout explicitly.
        for (i, entry) in self
            .git
            .entries()
            .map_err(|_| Reason::RepositoryUnverified)?
            .enumerate()
        {
            if i >= MAX_REF_DIR_ENTRIES {
                return Err(Reason::ResourceLimit);
            }
            let entry = entry.map_err(|_| Reason::RepositoryUnverified)?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("sharedindex."))
            {
                reasons.insert(Reason::IndexUnverified);
            }
        }
        Ok(reasons)
    }
}

fn has(dir: &Dir, name: &str) -> Check<bool> {
    optional_meta(dir, OsStr::new(name)).map(|meta| meta.is_some())
}

fn exact_child(parent: &Dir, selected: &str, budget: &Budget) -> Check<bool> {
    let mut exact = false;
    let alias = selected.to_lowercase();
    for (i, entry) in parent
        .entries()
        .map_err(|_| Reason::RefUnverified)?
        .enumerate()
    {
        if i >= MAX_REF_DIR_ENTRIES {
            return Err(Reason::ResourceLimit);
        }
        budget.remaining()?;
        let name = entry.map_err(|_| Reason::RefUnverified)?.file_name();
        if name == OsStr::new(selected) {
            exact = true;
        } else if name
            .to_str()
            .is_some_and(|other| other.to_lowercase() == alias)
        {
            return Err(Reason::RefUnverified);
        } else if name == OsStr::new(&format!("{selected}.lock")) {
            return Err(Reason::OperationInProgress);
        }
    }
    Ok(exact)
}

fn packed_exact(data: &[u8], selected: &str) -> Check<Option<String>> {
    if !data.is_empty() && data.last() != Some(&b'\n') {
        return Err(Reason::RefUnverified);
    }
    let mut exact = None;
    let alias = selected.to_lowercase();
    for row in data
        .split(|&b| b == b'\n')
        .map(line)
        .filter(|row| !row.is_empty())
    {
        if row.starts_with(b"#") || row.starts_with(b"^") {
            continue;
        }
        let at = row
            .iter()
            .position(|&b| b == b' ')
            .ok_or(Reason::RefUnverified)?;
        let name = &row[at + 1..];
        if name == selected.as_bytes() {
            if exact.is_some() {
                return Err(Reason::RefUnverified);
            }
            exact = Some(read_oid(&row[..at]).ok_or(Reason::RefUnverified)?);
        } else if std::str::from_utf8(name).is_ok_and(|name| name.to_lowercase() == alias) {
            return Err(Reason::RefUnverified);
        }
    }
    Ok(exact)
}

fn read_oid(raw: &[u8]) -> Option<String> {
    if !matches!(raw.len(), 40 | 64) || !hex(raw, raw.len()) || raw.iter().all(|&b| b == b'0') {
        return None;
    }
    std::str::from_utf8(raw).ok().map(str::to_owned)
}
