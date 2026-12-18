use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::ExitCode;

use super::{display_patch, DiffSide, GitRepo};

const USAGE: &str = "Usage: forma-ide git status REPO\n       forma-ide git log REPO [COUNT]\n       forma-ide git diff REPO --staged|--unstaged [--summary]\n       forma-ide git stage REPO -- RELATIVE_FILE\n       forma-ide git unstage REPO -- RELATIVE_FILE\n       forma-ide git commit-preview REPO\n       forma-ide git commit REPO --confirm TOKEN --message MESSAGE\n       forma-ide git commit REPO --confirm TOKEN --message-stdin\nRequires Git 2.36+ and a trusted ordinary local worktree. Commit is explicit, ordinary-branch only, never stages files and refuses active/configured hooks or suspicious staged content. No remote operations.";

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
