#![forbid(unsafe_code)]
use forma_data::reviewed_edit::Review;
use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    process::ExitCode,
};
const USAGE:&str="forma-review preview WORKSPACE RELATIVE_FILE START END REPLACEMENT\nforma-review apply WORKSPACE RELATIVE_FILE PRIVATE_STATE_DIR START END REPLACEMENT\nforma-review rollback WORKSPACE RELATIVE_FILE PRIVATE_STATE_DIR\n\nOne bounded UTF-8 hunk, physical byte offsets. Preview never writes. Apply and rollback require retyping a fresh consent phrase after the diff. State directory must already exist, be private (0700 on Unix) and outside the workspace. No model, network, commands, or automatic consent.";
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("forma-review: {e}");
            ExitCode::FAILURE
        }
    }
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let mode = args.next().ok_or("expected action (see --help)")?;
    let mut out = io::stdout().lock();
    if mode == "--help" || mode == "-h" {
        writeln!(out, "{USAGE}")?;
        return Ok(());
    }
    let mode = mode.to_str().ok_or("invalid action")?;
    if !matches!(mode, "preview" | "apply" | "rollback") {
        return Err("invalid action".into());
    }
    let mut next = || args.next().ok_or("missing argument (see --help)");
    let root = PathBuf::from(next()?);
    let rel = PathBuf::from(next()?);
    let state = if mode == "preview" {
        None
    } else {
        Some(PathBuf::from(next()?))
    };
    let review = if mode == "rollback" {
        Review::rollback(&root, &rel, state.as_ref().unwrap())?
    } else {
        let n = |s: OsString| {
            s.to_str()
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or("expected byte offset")
        };
        let start = n(next()?)?;
        let end = n(next()?)?;
        let new = next()?
            .into_string()
            .map_err(|_| "invalid replacement encoding")?;
        Review::edit(&root, &rel, start..end, &new)?
    };
    if args.next().is_some() {
        return Err("unexpected arguments".into());
    }
    writeln!(out, "{}", review.preview())?;
    if let Some(state) = state {
        writeln!(out, "To confirm, type: {}", review.confirmation())?;
        out.flush()?;
        let mut line = String::new();
        io::stdin().lock().take(100).read_line(&mut line)?;
        let answer = line.trim_end_matches(['\r', '\n']);
        review.commit(&state, answer)?;
        writeln!(
            out,
            "{}",
            if mode == "rollback" {
                "rolled back"
            } else {
                "applied"
            }
        )?;
    }
    out.flush()?;
    Ok(())
}
