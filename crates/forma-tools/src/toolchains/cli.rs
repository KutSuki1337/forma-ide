use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use super::{
    discover, probe, rust_targets, CandidateKind, CandidateOrigin, RustTargetInventory,
    RustTargetStatus, Selection, Tool,
};

const USAGE: &str = "Usage: forma-ide tools list [TOOL]\n       forma-ide tools version TOOL -- ABSOLUTE_EXECUTABLE\n       forma-ide tools version npm --node ABSOLUTE_NODE -- ABSOLUTE_NPM_CLI_JS\n       forma-ide tools rust-targets [--target TRIPLE] -- ABSOLUTE_RUSTUP_TOOLCHAIN\nTools: rustc, cargo, python, cmake, ninja, make, node, npm.\nListing never runs a tool. Version runs only an explicitly trusted installed binary; no downloads or installs. Rust targets reports local std archive presence only, not linker or execution readiness.";

pub fn cli(args: &[OsString]) -> io::Result<ExitCode> {
    match args {
        [flag] if flag == "--help" || flag == "-h" => {
            writeln!(io::stdout().lock(), "{USAGE}")?;
            Ok(ExitCode::SUCCESS)
        }
        [list] if list == "list" => list_inventory(None),
        [list, tool] if list == "list" => match parse_tool(tool) {
            Some(tool) => list_inventory(Some(tool)),
            None => usage(),
        },
        [action, sep, path] if action == "rust-targets" && sep == "--" => {
            rust_target_inventory(Path::new(path), None)
        }
        [action, flag, target, sep, path]
            if action == "rust-targets" && flag == "--target" && sep == "--" =>
        {
            let Some(target) = target.to_str() else {
                return usage();
            };
            rust_target_inventory(Path::new(path), Some(target))
        }
        [version, tool, sep, path] if version == "version" && sep == "--" => {
            let Some(tool) = parse_tool(tool) else {
                return usage();
            };
            report(Selection::Executable {
                tool,
                path: Path::new(path),
            })
        }
        [version, npm, node_flag, node, sep, entry]
            if version == "version" && npm == "npm" && node_flag == "--node" && sep == "--" =>
        {
            report(Selection::Npm {
                node: Path::new(node),
                entry: Path::new(entry),
            })
        }
        _ => usage(),
    }
}

fn parse_tool(arg: &std::ffi::OsStr) -> Option<Tool> {
    let name = arg.to_str()?;
    Tool::ALL.into_iter().find(|tool| tool.name() == name)
}

fn usage() -> io::Result<ExitCode> {
    writeln!(io::stderr().lock(), "{USAGE}")?;
    Ok(ExitCode::from(2))
}

fn report(selection: Selection<'_>) -> io::Result<ExitCode> {
    let version = probe(selection)?;
    let suffix = if version.qualifier_omitted {
        " (build suffix omitted)"
    } else {
        ""
    };
    writeln!(
        io::stdout().lock(),
        "{} {}{suffix}",
        version.tool.name(),
        version.number
    )?;
    Ok(ExitCode::SUCCESS)
}

fn rust_target_inventory(path: &Path, target: Option<&str>) -> io::Result<ExitCode> {
    let report = rust_targets(path, target)?;
    let mut out = io::stdout().lock();
    match report {
        RustTargetInventory::NotVerified(reason) => {
            writeln!(out, "not_verified\t{}", reason.code())?;
            Ok(ExitCode::FAILURE)
        }
        RustTargetInventory::Observed {
            targets,
            other_declared_targets,
        } => {
            let mut verified = true;
            for row in targets {
                writeln!(out, "{}\t{}", row.triple, row.status.code())?;
                verified &= row.status != RustTargetStatus::NotVerified;
            }
            if other_declared_targets != 0 {
                writeln!(out, "other_declared_targets\t{other_declared_targets}")?;
            }
            Ok(if verified {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
    }
}

fn list_inventory(filter: Option<Tool>) -> io::Result<ExitCode> {
    let result = discover()?;
    let mut out = io::stdout().lock();
    let mut listed = 0;
    for item in result
        .candidates
        .into_iter()
        .filter(|item| filter.is_none_or(|tool| item.tool == tool))
    {
        listed += 1;
        let origin = match item.origin {
            CandidateOrigin::Path => "PATH",
            CandidateOrigin::InstalledRustToolchain => "installed Rust",
        };
        let kind = match item.kind {
            CandidateKind::ExecutableCandidate => "not probed",
            CandidateKind::ManagedLauncher => "launcher: not probed",
            CandidateKind::NpmEntry => "npm script: select Node explicitly",
        };
        writeln!(
            out,
            "{}\t{}\t[{origin}; {kind}]",
            item.tool.name(),
            display_path(&item.path)
        )?;
    }
    if listed == 0 {
        writeln!(out, "No matching tools found in the bounded local search.")?;
    }
    if result.capped {
        writeln!(
            out,
            "The local search reached its directory or result limit."
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

fn display_path(path: &Path) -> String {
    // Debug formatting retains escaped non-UTF-8 path bytes and controls.
    // Remove any direction controls that a platform's Debug leaves literal.
    let mut safe = String::new();
    for ch in format!("{:?}", path.as_os_str()).chars() {
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            safe.extend(ch.escape_unicode());
        } else {
            safe.push(ch);
        }
    }
    safe
}
