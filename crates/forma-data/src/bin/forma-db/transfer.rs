use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use forma_data::typed_csv::{TransferLimits, MAX_CSV_BYTES};
use forma_data::SqliteSession;
use std::io::{self, Write};
use std::path::Path;

type Error = Box<dyn std::error::Error>;

pub(super) fn table_info(db: &Path, table: &str, out: &mut impl Write) -> Result<(), Error> {
    let info = SqliteSession::open_read_only(db)?.typed_table_info(table)?;
    writeln!(
        out,
        "strict={} has_triggers={}",
        info.strict, info.has_triggers
    )?;
    writeln!(
        out,
        "name\tdeclared_type\tnot_null\tprimary_key_position\thas_default"
    )?;
    for c in info.columns {
        writeln!(
            out,
            "{:?}\t{:?}\t{}\t{}\t{}",
            c.name, c.declared_type, c.not_null, c.primary_key_position, c.has_default
        )?;
    }
    Ok(())
}

pub(super) fn export(
    db: &Path,
    table: &str,
    dest: &Path,
    out: &mut impl Write,
) -> Result<(), Error> {
    let exists = std::fs::symlink_metadata(dest);
    if exists.is_ok() || exists.is_err_and(|e| e.kind() != io::ErrorKind::NotFound) {
        return Err(
            "export destination already exists or is inaccessible; choose a new file".into(),
        );
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut source = SqliteSession::open_read_only(db)?;
    let mut staged = tempfile::Builder::new()
        .prefix(".forma-csv-")
        .tempfile_in(parent)?;
    let rows = source.export_typed_csv(table, staged.as_file_mut(), TransferLimits::default())?;
    staged.as_file().sync_all()?;
    staged.persist_noclobber(dest).map_err(|e| e.error)?;
    #[cfg(unix)]
    std::fs::File::open(parent)
        .and_then(|d| d.sync_all())
        .map_err(|_| "CSV file was published; directory durability could not be confirmed")?;
    writeln!(out, "exported; rows={rows}")?;
    Ok(())
}

pub(super) fn import(
    db: &Path,
    table: &str,
    source: &Path,
    out: &mut impl Write,
) -> Result<(), Error> {
    if !std::fs::symlink_metadata(source)?.is_file() {
        return Err("typed import requires an existing regular CSV file".into());
    }
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let csv = cap_std::fs::File::open_ambient_with(source, &options, cap_std::ambient_authority())?;
    let metadata = csv.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_CSV_BYTES as u64 {
        return Err("typed CSV input is not a regular file within the byte limit".into());
    }
    let rows = SqliteSession::open_existing(db)?.import_typed_csv(
        table,
        csv,
        TransferLimits::default(),
    )?;
    writeln!(out, "imported; rows={rows}")?;
    Ok(())
}
