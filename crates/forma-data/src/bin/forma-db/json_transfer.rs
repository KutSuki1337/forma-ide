use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use forma_data::typed_json::{Limits, MAX_JSON_BYTES};
use forma_data::SqliteSession;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

type Error = Box<dyn std::error::Error>;

fn reject_existing(destination: &Path) -> Result<(), Error> {
    match fs::symlink_metadata(destination) {
        Ok(_) => Err("JSON export destination already exists; choose a new file".into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn export(
    db: &Path,
    table: &str,
    destination: &Path,
    out: &mut impl Write,
) -> Result<(), Error> {
    let leaf = destination
        .file_name()
        .ok_or("expected new JSON filename")?;
    reject_existing(destination)?;
    let selected_parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Canonicalize only the selected directory; never follow the output leaf.
    let parent = selected_parent.canonicalize()?;
    let destination = parent.join(leaf);
    reject_existing(&destination)?;
    let mut source = SqliteSession::open_read_only(db)?;
    let mut stage = tempfile::Builder::new()
        .prefix(".forma-json-")
        .tempfile_in(&parent)?;
    let rows = source.export_typed_json(table, stage.as_file_mut(), Limits::default())?;
    stage.as_file().sync_all()?;
    if selected_parent.canonicalize().ok().as_deref() != Some(parent.as_path())
        || !fs::symlink_metadata(&parent).is_ok_and(|m| m.is_dir())
    {
        return Err("JSON export directory changed; no file published".into());
    }
    reject_existing(&destination)?;
    stage.persist_noclobber(destination).map_err(|e| e.error)?;
    #[cfg(unix)]
    fs::File::open(&parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| "JSON file was published; directory durability could not be confirmed")?;
    writeln!(out, "exported; rows={rows}")?;
    Ok(())
}

pub(super) fn import(
    db: &Path,
    table: &str,
    source: &Path,
    out: &mut impl Write,
) -> Result<(), Error> {
    if !fs::symlink_metadata(source)?.is_file() {
        return Err("typed JSON import requires an existing regular JSON file".into());
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file =
        cap_std::fs::File::open_ambient_with(source, &options, cap_std::ambient_authority())?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_JSON_BYTES as u64 {
        return Err("typed JSON input is not a regular file within the byte limit".into());
    }
    let rows =
        SqliteSession::open_existing(db)?.import_typed_json(table, file, Limits::default())?;
    writeln!(out, "imported; rows={rows}")?;
    Ok(())
}
