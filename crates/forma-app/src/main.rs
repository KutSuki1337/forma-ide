mod local_tools;
mod project;

use std::error::Error;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

const MAX_READ: u64 = 8 * 1024 * 1024;

fn inspect(file: impl Read + Seek, offset: u64, length: u64, out: impl Write) -> io::Result<u64> {
    let mut file = file;
    if length > MAX_READ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "inspect length exceeds 8 MiB",
        ));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut out = out;
    io::copy(&mut file.take(length), &mut out)
}

fn number(s: &OsString) -> Result<u64, Box<dyn Error>> {
    Ok(s.to_str()
        .ok_or("offset and length must be ASCII integers")?
        .parse()?)
}

fn hex_bytes(s: &OsString) -> Result<Vec<u8>, Box<dyn Error>> {
    let bytes = s.to_str().ok_or("hex must be ASCII")?.as_bytes();
    if bytes.len() > (MAX_READ * 2) as usize
        || !bytes.len().is_multiple_of(2)
        || !bytes.iter().all(u8::is_ascii_hexdigit)
    {
        return Err("hex must contain pairs of hexadecimal digits (up to 8 MiB decoded)".into());
    }
    let nibble = |b: u8| (b as char).to_digit(16).unwrap_or(0) as u8;
    Ok(bytes
        .chunks_exact(2)
        .map(|p| nibble(p[0]) * 16 + nibble(p[1]))
        .collect())
}

fn language_worker(args: &[OsString]) -> Result<ExitCode, Box<dyn Error>> {
    match args {
        [cmd] if cmd == "languages" => (),
        [cmd, _file] if cmd == "symbols" || cmd == "diagnostics" || cmd == "highlight" || cmd == "folds" => (),
        [cmd, _file, _name] if cmd == "goto" => (),
        _ => return Err(
            "use lang languages, lang symbols FILE, lang diagnostics FILE, lang highlight FILE, lang folds FILE, or lang goto FILE NAME"
                .into(),
        ),
    }
    let exe = std::env::current_exe()?
        .with_file_name(format!("forma-lang{}", std::env::consts::EXE_SUFFIX));
    if !exe.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(
            "language worker is not installed next to Forma IDE; build the complete workspace"
                .into(),
        );
    }
    let cmd = forma_tools::CommandSpec::new(exe)
        .args(args)
        .timeout(std::time::Duration::from_secs(30))
        .capture_limit(forma_tools::MAX_CAPTURE_BYTES);
    let response = forma_tools::run(&cmd)?;
    if response.stdout_truncated || response.stderr_truncated {
        return Err("language worker exceeded its output budget".into());
    }
    if response.timed_out {
        return Err("language worker timed out".into());
    }
    io::stdout().write_all(&response.stdout)?;
    io::stderr().write_all(&response.stderr)?;
    Ok(ExitCode::from(
        response
            .exit_code
            .and_then(|code| u8::try_from(code).ok())
            .unwrap_or(1),
    ))
}

fn run() -> Result<ExitCode, Box<dyn Error>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => forma_ui::run(None)?,
        [arg] if arg == "--help" || arg == "-h" => {
            println!("Forma IDE\n  forma-ide [--] [FILE]\n  forma-ide inspect FILE OFFSET LENGTH\n  forma-ide line-offset FILE LINE_1_BASED\n  forma-ide find-bytes FILE START HEX\n  forma-ide patch-copy FILE DEST OFFSET DELETE_LEN HEX\n  forma-ide snapshot INPUT OUTPUT WIDTH HEIGHT SCALE\n  forma-ide search ROOT LITERAL\n  forma-ide tools list\n  forma-ide tools version TOOL -- ABSOLUTE_PATH\n  forma-ide run PROGRAM [ARG ...]\n  forma-ide tests list|run|retry PROJECT [OPTIONS]\n  forma-ide project preview-vscode ABSOLUTE.code-workspace (metadata counts, JSONC subset, no apply)\n  forma-ide project preview-vs FILE\n  forma-ide project preview-jetbrains FILE\n  forma-ide project new-rust-cli NEW_DIR\n  forma-ide git status|log|diff REPO [OPTIONS]\n  forma-ide git branches REPO [--limit N]\n  forma-ide git switch-preview REPO --to LOCAL_BRANCH\n  forma-ide git blame REPO --commit OID --lines FIRST LAST -- RELATIVE_FILE\n  forma-ide git stage|unstage REPO -- RELATIVE_FILE\n  forma-ide git hunk-preview REPO --stage|--unstage -- RELATIVE_FILE\n  forma-ide git hunk-apply REPO --stage|--unstage NUMBER --confirm TOKEN -- RELATIVE_FILE\n  forma-ide git commit-preview REPO\n  forma-ide git commit REPO --confirm TOKEN --message MESSAGE\n  forma-ide lang languages|symbols|diagnostics|highlight|folds|goto [FILE] [NAME]\n  forma-ide terminal [--cwd DIR] /absolute/executable [ARG ...]\n  forma-ide debug python PYTHON DEBUGPY_HOME SCRIPT LINE [--show-locals] [--stop]\n  forma-ide uuid\n  forma-ide base64 encode|decode\n  forma-ide timestamp from-unix|from-unix-ms|to-unix VALUE\n  forma-ide color '#RRGGBB'");
        }
        [arg] if arg == "--version" || arg == "-V" => {
            println!("Forma IDE {}", env!("CARGO_PKG_VERSION"))
        }
        [mode] if mode == "uuid" => println!("{}", local_tools::uuid_v4()?),
        [mode, format, value] if mode == "timestamp" => println!(
            "{}",
            local_tools::timestamp(
                format.to_str().ok_or("timestamp mode must be UTF-8")?,
                value.to_str().ok_or("timestamp input must be UTF-8")?
            )?
        ),
        [mode, value] if mode == "color" => println!(
            "{}",
            local_tools::color(value.to_str().ok_or("color must be valid UTF-8")?)?
        ),
        [mode, action] if mode == "base64" && (action == "encode" || action == "decode") => {
            local_tools::base64(action == "encode", io::stdin().lock(), io::stdout().lock())?;
        }
        [mode, root, literal] if mode == "search" => {
            let literal = literal
                .to_str()
                .ok_or("search literal must be valid UTF-8")?;
            println!(
                "{}",
                serde_json::to_string(&forma_search::search(root, literal)?)?
            );
        }
        [mode, file, line] if mode == "line-offset" => {
            let line = number(line)?;
            if line == 0 {
                return Err("line numbers start at 1".into());
            }
            let doc = forma_text::PagedDocument::open(file)?;
            let mut rows = doc.new_line_index();
            let cancel = AtomicBool::new(false);
            while rows.known_line_count() < line && !rows.is_complete() {
                doc.index_next(&mut rows, 8 * 1024 * 1024, &cancel)?;
            }
            match doc.indexed_line_start(&rows, line - 1, &cancel)? {
                Some(offset) => println!("{offset}"),
                None => return Ok(ExitCode::FAILURE),
            }
        }
        [mode, file, start, pattern] if mode == "find-bytes" => {
            let doc = forma_text::PagedDocument::open(file)?;
            let bytes = hex_bytes(pattern)?;
            if let Some(offset) = doc.find(&bytes, number(start)?, &AtomicBool::new(false))? {
                println!("{offset}");
            } else {
                return Ok(ExitCode::FAILURE);
            }
        }
        [mode, file, out, offset, deletion, patch] if mode == "patch-copy" => {
            let mut doc = forma_text::PagedDocument::open(file)?;
            let start = number(offset)?;
            let end = start
                .checked_add(number(deletion)?)
                .ok_or("deletion end exceeds u64")?;
            doc.replace(start..end, &hex_bytes(patch)?)?;
            doc.export_new(out, &AtomicBool::new(false))?;
        }
        [mode, file, out, width, height, scale] if mode == "snapshot" => {
            forma_ui::snapshot(
                Some(Path::new(file)),
                Path::new(out),
                number(width)?.try_into()?,
                number(height)?.try_into()?,
                scale.to_str().ok_or("scale must be valid UTF-8")?.parse()?,
            )?;
        }
        [mode, file, offset, length] if mode == "inspect" => {
            inspect(
                File::open(file)?,
                number(offset)?,
                number(length)?,
                io::stdout().lock(),
            )?;
        }
        [mode, action, file] if mode == "project" && action == "preview-vscode" => {
            println!(
                "{}",
                serde_json::to_string(&project::preview_vscode(Path::new(file))?)?
            );
        }
        [mode, action, file] if mode == "project" && action == "preview-vs" => {
            println!(
                "{}",
                serde_json::to_string(&project::vs_solution::preview(Path::new(file))?)?
            );
        }
        [mode, action, file] if mode == "project" && action == "preview-jetbrains" => {
            println!(
                "{}",
                serde_json::to_string(&project::jetbrains_run::preview(Path::new(file))?)?
            );
        }
        [mode, action, file] if mode == "project" && action == "new-rust-cli" => {
            project::create_rust_cli(Path::new(file))?;
        }
        [mode, tail @ ..] if mode == "git" => {
            return Ok(forma_tools::git::cli(tail)?);
        }
        [mode, tail @ ..] if mode == "lang" => return language_worker(tail),
        [mode, tail @ ..] if mode == "tools" => return Ok(forma_tools::toolchains::cli(tail)?),
        [mode, tail @ ..] if mode == "terminal" => {
            return Ok(forma_tools::terminal::cli(tail)?);
        }
        [mode, tail @ ..] if mode == "debug" => {
            return Ok(forma_tools::dap::cli(tail)?);
        }
        [mode, tail @ ..] if mode == "tests" => {
            return Ok(forma_tools::cargo_tests::cli(tail)?);
        }
        [mode, program, tail @ ..] if mode == "run" => {
            let cmd = forma_tools::CommandSpec::new(program).args(tail.iter());
            let result = forma_tools::run(&cmd)?;
            io::stdout().write_all(&result.stdout)?;
            io::stderr().write_all(&result.stderr)?;
            if result.stdout_truncated || result.stderr_truncated {
                eprintln!("forma-ide: process output truncated at the configured limit");
            }
            return Ok(ExitCode::from(
                result
                    .exit_code
                    .and_then(|code| u8::try_from(code).ok())
                    .unwrap_or(1),
            ));
        }
        [mode, file] if mode == "--" => forma_ui::run(Some(PathBuf::from(file)))?,
        [file]
            if ![
                "inspect",
                "find-bytes",
                "patch-copy",
                "snapshot",
                "run",
                "base64",
                "color",
                "--",
            ]
            .iter()
            .any(|mode| file == *mode) =>
        {
            forma_ui::run(Some(PathBuf::from(file)))?
        }
        _ => return Err("invalid arguments (see --help)".into()),
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    run().unwrap_or_else(|error| {
        eprintln!("forma-ide: {error}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn inspect_returns_exact_window_or_short_eof() {
        let mut output = Vec::new();
        assert_eq!(
            inspect(Cursor::new(b"abcde"), 2, 8, &mut output).unwrap(),
            3
        );
        assert_eq!(output, b"cde");
    }
    #[test]
    fn inspect_rejects_excessive_window() {
        assert_eq!(
            inspect(Cursor::new(b"a"), 0, MAX_READ + 1, io::sink())
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
