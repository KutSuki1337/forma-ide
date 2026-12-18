//! The separate scratch command requires a terminal and a bounded explicit
//! draft file. No pipe/argument-based approval or preview-only fallback.
use forma_data::cell_edit::{scratch::ScratchReview, Draft, MAX_DRAFT_BYTES};
use rustix::fs::{self, FileType, Mode, OFlags};
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::Path;

pub(super) fn run(
    source: &Path,
    output: &Path,
    draft_path: &Path,
    out: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "scratch cell edit requires a local interactive terminal; no piped approval".into(),
        );
    }
    let chosen =
        fs::lstat(draft_path).map_err(|_| "expected an existing ordinary typed draft file")?;
    if FileType::from_raw_mode(chosen.st_mode) != FileType::RegularFile {
        return Err("expected an existing ordinary typed draft file".into());
    }
    let fd = fs::open(
        draft_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "expected an existing ordinary typed draft file")?;
    let opened = fs::fstat(&fd).map_err(|_| "cannot inspect typed scratch draft file")?;
    if opened.st_dev != chosen.st_dev || opened.st_ino != chosen.st_ino {
        return Err("typed scratch draft file changed during open".into());
    }
    let file: std::fs::File = fd.into();
    let meta = file
        .metadata()
        .map_err(|_| "cannot inspect typed scratch draft file")?;
    if !meta.is_file() || meta.len() > MAX_DRAFT_BYTES as u64 {
        return Err("scratch edit requires a regular draft file no larger than 32 KiB".into());
    }
    let mut input = Vec::new();
    file.take((MAX_DRAFT_BYTES + 1) as u64)
        .read_to_end(&mut input)
        .map_err(|_| "cannot read typed scratch draft file")?;
    let draft = Draft::from_json(&input)?;
    drop(input);
    let review = ScratchReview::stage(source, output, draft)?;
    review.preview().write_json(&mut *out)?;
    writeln!(out)?;
    writeln!(
        out,
        "The source is read-only. This edit can publish only scratch.sqlite inside the selected new directory."
    )?;
    writeln!(out, "Confirm by typing: {}", review.confirmation_phrase())?;
    out.flush()?;
    let mut line = String::new();
    io::stdin()
        .lock()
        .take(80)
        .read_line(&mut line)
        .map_err(|_| "cannot read scratch edit confirmation")?;
    if !line.ends_with('\n') {
        return Err("scratch cell edit was not confirmed".into());
    }
    let confirmation = line.trim_end_matches(['\r', '\n']);
    review.apply(confirmation)?;
    writeln!(
        out,
        "scratch copy published as scratch.sqlite; rows_changed=1"
    )?;
    Ok(())
}
