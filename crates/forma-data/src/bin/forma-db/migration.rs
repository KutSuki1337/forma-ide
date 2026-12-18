use forma_data::{
    schema_migration::{compare_schema, MigrationPlan},
    SqliteSession,
};
use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::Path,
};

type Error = Box<dyn std::error::Error>;
pub(super) fn run(
    action: &str,
    target: &Path,
    reference: &Path,
    out: &mut impl Write,
) -> Result<(), Error> {
    let desired = SqliteSession::open_read_only(reference)
        .map_err(|_| "could not open the selected reference database read-only")?;
    let needs_write = matches!(action, "validate-schema" | "apply-schema");
    let mut baseline = if needs_write {
        SqliteSession::open_existing(target)
    } else {
        SqliteSession::open_read_only(target)
    }
    .map_err(|_| "could not open the selected target database")?;
    if action == "compare-schema" {
        writeln!(out, "{}", compare_schema(&baseline, &desired)?.render())?;
        return Ok(());
    }
    let plan = MigrationPlan::create(&baseline, &desired)?;
    write!(out, "{}", plan.render())?;
    out.flush()?;
    if action == "plan-schema" {
        return Ok(());
    }
    if plan.blocked() {
        return Err("schema migration blocked; nothing ran".into());
    }
    if plan.steps() == 0 {
        return Ok(());
    }
    if action == "validate-schema" {
        let count = plan.validate(&mut baseline, &desired)?;
        writeln!(out, "validated; rolled back; statements={count}")?;
    } else {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(
                "apply-schema requires a local interactive terminal; no piped approval".into(),
            );
        }
        writeln!(
            out,
            "Confirm the above exact plan by typing: {}",
            plan.approval().ok_or("no applicable migration")?
        )?;
        out.flush()?;
        let mut line = String::new();
        io::stdin().lock().take(100).read_line(&mut line)?;
        let count = plan.apply(&mut baseline, &desired, line.trim_end_matches(['\r', '\n']))?;
        writeln!(out, "applied; statements={count}")?;
    }
    Ok(())
}
