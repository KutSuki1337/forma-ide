use forma_data::table_viewer::{Options, Viewer};
use std::{io::Write, path::Path};
pub(super) fn run(
    path: &Path,
    table: &str,
    options: Options<'_>,
    out: &mut impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut viewer = Viewer::open(path)?;
    viewer.page(table, options)?.write_json(&mut *out)?;
    writeln!(out)?;
    Ok(())
}
