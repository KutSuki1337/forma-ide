use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use super::{
    display_patch, preview_blame, preview_branch_create, preview_graph, preview_switch,
    BlamePreview, BlameRange, BranchCreateReview, BranchHead, DiffSide, GitRepo, GraphParent,
    GraphPreview, HunkSide, SwitchIndex, SwitchStatus, SwitchTarget, Tracking,
    DEFAULT_BRANCH_LIMIT, DEFAULT_GRAPH_LIMIT,
};

const USAGE: &str = "Usage: forma-ide git status REPO\n       forma-ide git branches REPO [--limit N]\n       forma-ide git switch-preview REPO --to LOCAL_BRANCH\n       forma-ide git branch-create-preview REPO --name NEW --commit FULL_OID\n       forma-ide git log REPO [COUNT]\n       forma-ide git graph-preview REPO --commit FULL_OID [--limit N]\n       forma-ide git blame REPO --commit FULL_OID --lines FIRST LAST -- RELATIVE_FILE\n       forma-ide git diff REPO --staged|--unstaged [--summary]\n       forma-ide git stage REPO -- RELATIVE_FILE\n       forma-ide git unstage REPO -- RELATIVE_FILE\n       forma-ide git hunk-preview REPO --stage|--unstage -- RELATIVE_FILE\n       forma-ide git hunk-apply REPO --stage|--unstage NUMBER --confirm TOKEN -- RELATIVE_FILE\n       forma-ide git commit-preview REPO\n       forma-ide git commit REPO --confirm TOKEN --message MESSAGE\n       forma-ide git commit REPO --confirm TOKEN --message-stdin\nRequires Git 2.36+ and a trusted ordinary local worktree. Commit is explicit, ordinary-branch only, never stages files and refuses active/configured hooks or suspicious staged content. No remote operations.";

pub fn cli(args: &[OsString]) -> io::Result<ExitCode> {
    if matches!(args,[flag] if flag=="-h" || flag=="--help") {
        writeln!(io::stdout().lock(), "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let [action, dir, tail @ ..] = args else {
        return usage();
    };
    match (action.to_str(), tail) {
        (Some("status"), []) => {
            let status = GitRepo::open(Path::new(dir))?.status()?;
            let mut out = io::stdout().lock();
            let branch = status.branch.as_ref().map(|p| p.display());
            writeln!(
                out,
                "branch: {} ({})",
                branch
                    .as_deref()
                    .unwrap_or(if status.detached { "detached" } else { "?" }),
                status.head.as_deref().unwrap_or("unborn")
            )?;
            for entry in status.entries {
                write!(out, "{}{}\t", entry.index, entry.worktree)?;
                if let Some(from) = entry.original_path {
                    write!(out, "{} -> ", from.display())?;
                }
                writeln!(out, "{}", entry.path.display())?;
            }
        }
        (Some("branches"), [] | [_, _]) => {
            let limit = match tail {
                [] => DEFAULT_BRANCH_LIMIT,
                [flag, value] if flag == "--limit" => {
                    let Some(limit) = value.to_str().and_then(|value| value.parse().ok()) else {
                        return usage();
                    };
                    limit
                }
                _ => return usage(),
            };
            let listing = GitRepo::open(Path::new(dir))?.branches(limit)?;
            let mut out = io::stdout().lock();
            match listing.head {
                BranchHead::Attached { branch, oid } => {
                    writeln!(out, "HEAD: {} ({oid})", branch.display_branch())?
                }
                BranchHead::Detached { oid } => writeln!(out, "HEAD: detached ({oid})")?,
                BranchHead::Unborn { branch } => {
                    writeln!(out, "HEAD: {} (unborn)", branch.display_branch())?
                }
            }
            for branch in listing.branches {
                let selected = if branch.current { '*' } else { ' ' };
                write!(
                    out,
                    "{selected} {}\t{}",
                    branch.reference.display_branch(),
                    branch.oid
                )?;
                if let Some(target) = branch.symbolic_target {
                    write!(out, "\tsymbolic: {}", target.display())?;
                }
                if let Some(upstream) = branch.upstream {
                    write!(out, "\tupstream: {}", upstream.reference.display())?;
                    match upstream.tracking {
                        Tracking::Exact { ahead, behind } => {
                            write!(out, "\tahead: {ahead}\tbehind: {behind}")?
                        }
                        Tracking::Unavailable(reason) => {
                            write!(out, "\tahead/behind unavailable: {}", reason.label())?
                        }
                    }
                }
                writeln!(out)?;
            }
            if listing.more {
                writeln!(out, "Limit reached; more local branches exist.")?;
            }
        }
        (Some("branch-create-preview"), [name_flag, name, commit_flag, oid])
            if name_flag == "--name" && commit_flag == "--commit" =>
        {
            let (Some(name), Some(oid)) = (name.to_str(), oid.to_str()) else {
                return usage();
            };
            let preview = preview_branch_create(Path::new(dir), name, oid)?;
            let mut out = io::stdout().lock();
            let code = match preview.review {
                BranchCreateReview::Checkpoint { token } => {
                    writeln!(out, "branch creation review: checkpoint")?;
                    writeln!(out, "branch: {}", preview.name.display_branch())?;
                    writeln!(out, "local commit: {}", preview.oid)?;
                    writeln!(out, "review token: {token}")?;
                    ExitCode::SUCCESS
                }
                BranchCreateReview::Refused(reason) => {
                    writeln!(out, "branch creation review: refused")?;
                    writeln!(out, "branch: {}", preview.name.display_branch())?;
                    writeln!(out, "reason: {}", reason.code())?;
                    ExitCode::FAILURE
                }
            };
            writeln!(out, "Read-only checkpoint; no ref created. User/system policy and write permissions are not verified.")?;
            return Ok(code);
        }
        (Some("switch-preview"), [flag, target]) if flag == "--to" => {
            let Some(target) = target.to_str() else {
                return usage();
            };
            let snapshot = preview_switch(Path::new(dir), target)?;
            let mut out = io::stdout().lock();
            writeln!(out, "switch preview: {}", snapshot.status.code())?;
            match snapshot.head {
                Some(BranchHead::Attached { branch, oid }) => {
                    writeln!(out, "HEAD: attached {} ({oid})", branch.display_branch())?
                }
                Some(BranchHead::Detached { oid }) => writeln!(out, "HEAD: detached ({oid})")?,
                Some(BranchHead::Unborn { branch }) => {
                    writeln!(out, "HEAD: unborn {}", branch.display_branch())?
                }
                None => writeln!(out, "HEAD: not_verified")?,
            }
            let target = snapshot.target_name.display_branch();
            match snapshot.target {
                SwitchTarget::LocalCommit(oid) => writeln!(out, "target: {target} ({oid})")?,
                SwitchTarget::Missing => writeln!(out, "target: {target} (absent locally)")?,
                SwitchTarget::NotVerified => writeln!(out, "target: {target} (not_verified)")?,
            }
            match snapshot.index {
                SwitchIndex::Clean => writeln!(out, "index: clean")?,
                SwitchIndex::Staged { paths } => writeln!(out, "index: staged paths: {paths}")?,
                SwitchIndex::Conflicted { paths } => {
                    writeln!(out, "index: conflicted paths: {paths}")?
                }
                SwitchIndex::NotVerified => writeln!(out, "index: not_verified")?,
            }
            for (name, count) in [
                (
                    "tracked worktree changes",
                    snapshot.worktree.tracked_changes,
                ),
                ("untracked/ignored roots", snapshot.worktree.extra_roots),
            ] {
                match count {
                    Some(count) => writeln!(out, "{name}: {count}")?,
                    None => writeln!(out, "{name}: not_verified")?,
                }
            }
            for reason in snapshot.reasons {
                writeln!(out, "reason: {}", reason.code())?;
            }
            writeln!(
                out,
                "checkout policy: not_verified (user/system configuration not loaded)"
            )?;
            writeln!(out, "Read-only observation; no switch attempted.")?;
            if snapshot.status != SwitchStatus::ObservedClean {
                return Ok(ExitCode::FAILURE);
            }
        }
        (Some("graph-preview"), [commit, oid, args @ ..]) if commit == "--commit" => {
            let Some(oid) = oid.to_str() else {
                return usage();
            };
            let limit = match args {
                [] => DEFAULT_GRAPH_LIMIT,
                [flag, value] if flag == "--limit" => {
                    let Some(limit) = value.to_str().and_then(|n| n.parse().ok()) else {
                        return usage();
                    };
                    limit
                }
                _ => return usage(),
            };
            let preview = preview_graph(Path::new(dir), oid, limit)?;
            let mut out = io::stdout().lock();
            match preview {
                GraphPreview::Snapshot(graph) => {
                    let scope = if graph.is_truncated() {
                        "truncated"
                    } else {
                        "complete"
                    };
                    writeln!(out, "graph preview: {scope}")?;
                    writeln!(out, "nodes: {}", graph.node_count)?;
                    writeln!(out, "edges: {}", graph.edges.len())?;
                    writeln!(out, "frontier: {}", graph.frontier_count)?;
                    for root in graph.root_slots {
                        writeln!(out, "root: {root}")?;
                    }
                    for edge in graph.edges {
                        let (kind, parent) = match edge.parent {
                            GraphParent::Node(parent) => ("node", parent),
                            GraphParent::Frontier(parent) => ("frontier", parent),
                        };
                        writeln!(out, "edge: {} {} {kind} {parent}", edge.child, edge.order)?;
                    }
                }
                GraphPreview::Unavailable(reason) => {
                    writeln!(out, "graph preview unavailable: {}", reason.code())?;
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        (Some("log"), [] | [_]) => {
            let count = if let Some(value) = tail.first() {
                let Some(count) = value.to_str().and_then(|s| s.parse().ok()) else {
                    return usage();
                };
                count
            } else {
                25
            };
            let commits = GitRepo::open(Path::new(dir))?.log(count)?;
            let mut out = io::stdout().lock();
            for commit in commits {
                writeln!(
                    out,
                    "{}\t{}\t{}",
                    commit.oid,
                    commit.unix_seconds,
                    commit.display_subject()
                )?;
            }
        }
        (Some("blame"), [commit, oid, lines, first, last, separator, selected])
            if commit == "--commit" && lines == "--lines" && separator == "--" =>
        {
            let (Some(oid), Some(first), Some(last)) = (
                oid.to_str(),
                first.to_str().and_then(|n| n.parse().ok()),
                last.to_str().and_then(|n| n.parse().ok()),
            ) else {
                return usage();
            };
            let range = BlameRange::new(first, last)?;
            let preview = preview_blame(Path::new(dir), oid, range, Path::new(selected))?;
            let mut out = io::stdout().lock();
            match preview {
                BlamePreview::Snapshot(snapshot) => {
                    writeln!(out, "commit: {}", snapshot.commit_oid)?;
                    writeln!(out, "blob: {}", snapshot.blob_oid)?;
                    writeln!(out, "file lines: {}", snapshot.file_lines)?;
                    writeln!(out, "line\toriginal line\tcommit")?;
                    for row in snapshot.lines {
                        writeln!(
                            out,
                            "{}\t{}\t{}",
                            row.line, row.original_line, row.commit_oid
                        )?;
                    }
                }
                BlamePreview::Unavailable(reason) => {
                    writeln!(out, "blame unavailable: {}", reason.code())?;
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        (Some("diff"), [scope] | [scope, _]) => {
            let side = if scope == "--staged" {
                DiffSide::Staged
            } else if scope == "--unstaged" {
                DiffSide::Unstaged
            } else {
                return usage();
            };
            if tail.get(1).is_some_and(|s| s != "--summary") {
                return usage();
            }
            let repo = GitRepo::open(Path::new(dir))?;
            let mut out = io::stdout().lock();
            if tail.len() == 2 {
                for entry in repo.diff_summary(side)? {
                    if let (Some(inserted), Some(deleted)) = (entry.inserted, entry.deleted) {
                        write!(out, "+{inserted}\t-{deleted}\t")?;
                    } else {
                        write!(out, "binary\t")?;
                    }
                    if let Some(from) = entry.original_path {
                        write!(out, "{} -> ", from.display())?;
                    }
                    writeln!(out, "{}", entry.path.display())?;
                }
            } else {
                out.write_all(display_patch(&repo.diff_patch(side)?).as_bytes())?;
            }
        }
        (Some(operation @ ("stage" | "unstage")), [separator, selected]) if separator == "--" => {
            let repo = GitRepo::open(Path::new(dir))?;
            let result = if operation == "stage" {
                repo.stage(Path::new(selected))?
            } else {
                repo.unstage(Path::new(selected))?
            };
            let report = match (operation, result.changed) {
                ("stage", true) => "staged",
                ("unstage", true) => "unstaged",
                _ => "index unchanged",
            };
            writeln!(io::stdout().lock(), "{report}: {}", result.path.display())?;
        }
        (Some("hunk-preview"), [direction, separator, path]) if separator == "--" => {
            let Some(side) = hunk_side(direction) else {
                return usage();
            };
            let preview = GitRepo::open(Path::new(dir))?.preview_hunks(side, Path::new(path))?;
            let mut out = io::stdout().lock();
            writeln!(out, "hunks: {}", preview.path.display())?;
            for hunk in preview.hunks {
                writeln!(
                    out,
                    "hunk {} confirmation: {}",
                    hunk.number, hunk.confirmation
                )?;
                if let Some(patch) = hunk.display_patch() {
                    out.write_all(patch.as_bytes())?;
                } else {
                    writeln!(out, "(content withheld: possible private credentials)")?;
                }
            }
        }
        (Some("hunk-apply"), [direction, number, confirm, token, separator, path])
            if confirm == "--confirm" && separator == "--" =>
        {
            let (Some(side), Some(number), Some(token)) = (
                hunk_side(direction),
                number.to_str().and_then(|n| n.parse().ok()),
                token.to_str(),
            ) else {
                return usage();
            };
            let change =
                GitRepo::open(Path::new(dir))?.apply_hunk(side, Path::new(path), number, token)?;
            let label = if side == HunkSide::Stage {
                "staged"
            } else {
                "unstaged"
            };
            writeln!(
                io::stdout().lock(),
                "{label} hunk {}: {}",
                change.number,
                change.path.display()
            )?;
        }
        (Some("commit-preview"), []) => {
            let plan = GitRepo::open(Path::new(dir))?.preview_commit()?;
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "branch: {}\nHEAD: {}\nstaged tree: {}",
                plan.branch,
                plan.head.as_deref().unwrap_or("unborn"),
                plan.tree
            )?;
            for path in plan.changed_paths {
                writeln!(out, "  {}", path.display())?;
            }
            writeln!(out, "confirmation: {}", plan.confirmation)?;
        }
        (Some("commit"), [flag, token, message_mode, tail @ ..]) if flag == "--confirm" => {
            let Some(token) = token.to_str() else {
                return usage();
            };
            let repo = GitRepo::open(Path::new(dir))?;
            let message = match (message_mode.to_str(), tail) {
                (Some("--message"), [message]) => message
                    .to_str()
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "commit message must be UTF-8")
                    })?
                    .to_owned(),
                (Some("--message-stdin"), []) => {
                    let mut raw = Vec::new();
                    io::stdin()
                        .lock()
                        .take(super::commit::MAX_MESSAGE as u64 + 1)
                        .read_to_end(&mut raw)?;
                    if raw.len() > super::commit::MAX_MESSAGE {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "commit message exceeds 8 KiB",
                        ));
                    }
                    String::from_utf8(raw).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidInput, "commit message must be UTF-8")
                    })?
                }
                _ => return usage(),
            };
            let result = repo.commit_confirmed(token, &message)?;
            writeln!(
                io::stdout().lock(),
                "committed {} to {} (tree {})",
                result.oid,
                result.branch,
                result.tree
            )?;
        }
        _ => return usage(),
    }
    Ok(ExitCode::SUCCESS)
}

fn usage() -> io::Result<ExitCode> {
    writeln!(io::stderr().lock(), "{USAGE}")?;
    Ok(ExitCode::from(2))
}

fn hunk_side(flag: &std::ffi::OsStr) -> Option<HunkSide> {
    match flag.to_str() {
        Some("--stage") => Some(HunkSide::Stage),
        Some("--unstage") => Some(HunkSide::Unstage),
        _ => None,
    }
}
