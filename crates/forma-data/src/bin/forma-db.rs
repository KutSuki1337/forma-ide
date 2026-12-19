#![forbid(unsafe_code)]

use forma_data::{Cell, ResultPage, SqliteSession, TransactionEnd, MAX_SQL_BYTES};
use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[path = "forma-db/backup_cli.rs"]
mod backup_cli;
#[path = "forma-db/browse_cli.rs"]
mod browse_cli;
#[cfg(target_os = "linux")]
#[path = "forma-db/cell_scratch.rs"]
mod cell_scratch_cli;
#[path = "forma-db/explain_cli.rs"]
mod explain_cli;
#[path = "forma-db/json_transfer.rs"]
mod json_transfer;
#[path = "forma-db/migration.rs"]
mod migration;
#[path = "forma-db/transfer.rs"]
mod transfer;

type Error = Box<dyn std::error::Error>;
const USAGE: &str = "forma-db --strict-read-only <snapshot.db> schema|query|preview-select|preview-cell [SQL|-]\nforma-db --strict-read-only <snapshot.db> schema --catalog-json\nforma-db --strict-read-only <snapshot.db> table-sample -\nforma-db --strict-read-only <snapshot.db> table-relationships -\nforma-db <database> create|schema\nforma-db <database> query|preview|commit <SQL|->\nforma-db <database> preview-select|preview-cell -\nforma-db <database> apply-cell-to-scratch NEW_SCRATCH_DIR DRAFT_JSON\nforma-db <database> complete table PREFIX [--limit N]\nforma-db <database> complete column TABLE PREFIX [--limit N]\nforma-db <database> explain <SQL|-> [--param VALUE] [--limit N] [--max-bytes N] [--timeout-ms N]\nforma-db <database> table-info TABLE\nforma-db <database> inspect-table TABLE [--max-rows N] [--max-bytes N] [--timeout-ms N]\nforma-db <database> er-graph [--max-nodes N] [--max-edges N] [--max-rows N] [--max-bytes N] [--timeout-ms N]\nforma-db <database> export-typed TABLE NEW_CSV\nforma-db <database> import-typed TABLE CSV\nforma-db <database> export-json TABLE NEW_JSON\nforma-db <database> import-json TABLE JSON\nforma-db <target> compare-schema|plan-schema|validate-schema|apply-schema <reference-db>\nforma-db <before-db> compare-schema-json <after-db> [--max-rows N] [--max-bytes N] [--timeout-ms N]\nforma-db <source> backup|restore <new-db> [--max-bytes N] [--timeout-ms N]\nforma-db <database> browse TABLE [--limit N] [--after CURSOR]\n\nStrict read-only: select an existing standalone rollback-journal snapshot without journal companions. Refuses WAL before opening; does not create, checkpoint, recover or copy a database. Only schema, query, preview-select, preview-cell, table-sample and table-relationships are supported. Add --catalog-json to strict schema for a bounded table/column catalog without DDL, defaults or row values.\n\nTable-sample: explicitly read at most 16 rows from one ordinary rowid table in an inactive standalone UTF-8 snapshot. Supply the exact catalog table and full ordered names/types via bounded JSON stdin; no caller SQL. Binary, invalid UTF-8 and oversized text are length markers.\nDraft: [\"FORMA-SQLITE-TABLE-SAMPLE\",1,\"table\",[[\"column\",\"TEXT\"]]].\n\nTable-relationships: explicit catalog-selected table metadata (indexes and outgoing foreign keys), without SQL, rows, expressions or predicate contents.\nDraft: [\"FORMA-SQLITE-TABLE-RELATIONSHIPS\",1,\"table\",[[\"column\",\"TEXT\"]]].\n\ncreate   Create a new empty SQLite database; refuse to overwrite.\nschema   List schema objects without changing the database.\nquery    Read one result set. Output is a bounded, typed preview.\npreview  Execute a DDL/DML script inside a transaction, then roll back.\ncommit   Execute the entire script and persist it only on success.\n-        Read UTF-8 SQL from stdin (up to 1 MiB; 64 KiB for explain).\n\nInspect-table: show bounded JSON for one ordinary main table’s indexes and outgoing foreign keys, without reading user rows.\n\nPreview-select: read a structured SELECT draft from stdin (up to 32 KiB). Show a read-only SQL template and binding types, without executing the query or showing binding values.\nExample draft: [\"FORMA-SQLITE-SELECT\",1,\"table\",[\"column\"],[],[],10].\n\nPreview-cell: read a typed single-cell draft from stdin (up to 32 KiB). Requires a standalone UTF-8 snapshot, exact full declared primary key and expected value. Does not output row values or execute an update.\n\nApply-cell-to-scratch: Linux local owner-only scratch directory and interactive confirmation only. Publishes a new directory containing only scratch.sqlite after exact revalidation and one checked cell edit. Never edits the source or overwrites an existing path.\n\nComplete: quote real catalog names for one identifier fragment, not a SQL statement or editor buffer. Use an empty prefix to list a bounded initial set.\n\nExplain: show one read-only SQLite plan as bounded JSON without executing the query. Repeat --param by SQLite slot: null, i:INTEGER, r:REAL, t:TEXT or b:HEX. Do not pass credentials as CLI arguments.\n\nTyped CSV preserves SQLite storage classes in versioned, checksummed CSV (not spreadsheet CSV). Export does not overwrite; import appends to a matching eligible table in one transaction.\n\nTyped JSON uses exact SQLite types in a versioned, checksummed JSON document, not arbitrary JSON. Export never overwrites; import only appends in one transaction. Up to 32 MiB and 50,000 rows.\n\nSchema JSON: compare supported catalog metadata on two existing read-only SQLite databases. Does not compare raw definitions, test equivalence, or execute migrations.\n\nSchema: compare or plan without writing; validate runs and rolls back; apply requires interactive approval and never drops, renames or overwrites.\n\nBackup/restore: verified standalone SQLite snapshot with committed WAL data, no overwrite and no source changes. Maximum 128 MiB / 30 seconds; Ctrl+C cancels.\n\nBrowse: one bounded, read-only JSON page of typed values. Pass next_cursor to continue on the same table; oversized cell payloads are explicit omissions.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Some(error) = e.downcast_ref::<forma_data::strict_table_relationships::Error>() {
                let mut err = io::stderr().lock();
                let _ = error.write_json(&mut err).and_then(|()| writeln!(err));
                return ExitCode::FAILURE;
            }
            if let Some(error) = e.downcast_ref::<forma_data::strict_table_sample::Error>() {
                let mut err = io::stderr().lock();
                let _ = error.write_json(&mut err).and_then(|()| writeln!(err));
                return ExitCode::FAILURE;
            }
            if let Some(error) = e.downcast_ref::<forma_data::strict_catalog::Error>() {
                let mut err = io::stderr().lock();
                let _ = error.write_json(&mut err).and_then(|()| writeln!(err));
                return ExitCode::FAILURE;
            }
            eprintln!("forma-db: {}", e.to_string().escape_debug());
            if backup_cli::exit_cancelled(&e) {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run() -> Result<(), Error> {
    let mut args = env::args_os().skip(1);
    let first = args.next();
    let mut out = io::BufWriter::new(io::stdout().lock());
    if matches!(
        first.as_deref().and_then(|a| a.to_str()),
        Some("-h" | "--help")
    ) {
        writeln!(out, "{USAGE}")?;
        out.flush()?;
        return Ok(());
    }
    let strict = first.as_deref().and_then(|a| a.to_str()) == Some("--strict-read-only");
    let path = PathBuf::from(
        (if strict { args.next() } else { first }).ok_or("missing database path (see --help)")?,
    );
    let action = args.next().ok_or("missing action (see --help)")?;
    if strict
        && !matches!(
            action.to_str(),
            Some(
                "schema"
                    | "query"
                    | "preview-select"
                    | "preview-cell"
                    | "table-sample"
                    | "table-relationships"
            )
        )
    {
        return Err("strict read-only supports only schema, query, preview-select, preview-cell, table-sample and table-relationships; legacy preview executes a transaction".into());
    }
    match action.to_str() {
        Some("create" | "schema") => {
            let extra = args.next();
            if action == "schema" && extra.as_deref().is_some_and(|arg| arg == "--catalog-json") {
                if !strict || args.next().is_some() {
                    return Err(forma_data::strict_catalog::Error::InvalidArguments.into());
                }
                forma_data::strict_catalog::Catalog::read_snapshot(path)?.write_json(&mut out)?;
                writeln!(out)?;
            } else if extra.is_some() {
                return Err("unexpected arguments (see --help)".into());
            } else if action == "create" {
                SqliteSession::create_new(path)?;
                writeln!(out, "created")?;
            } else {
                let schema = if strict {
                    forma_data::strict_read_only::Reader::open(path)?.schema()?
                } else {
                    SqliteSession::open_read_only(path)?.schema()?
                };
                print_page(&mut out, schema)?;
            }
        }
        Some("table-sample") => {
            use forma_data::strict_table_sample::{Draft, Error, Sample};
            if !strict
                || args.next().as_deref().and_then(|s| s.to_str()) != Some("-")
                || args.next().is_some()
            {
                return Err(Error::InvalidArguments.into());
            }
            let draft = Draft::read_json(io::stdin().lock())?;
            Sample::read_snapshot(path, &draft)?.write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("table-relationships") => {
            use forma_data::strict_table_relationships::{Draft, Error, Relationships};
            if !strict
                || args.next().as_deref().and_then(|s| s.to_str()) != Some("-")
                || args.next().is_some()
            {
                return Err(
                    Error::Snapshot(forma_data::strict_catalog::Error::InvalidArguments).into(),
                );
            }
            let draft = Draft::read_json(io::stdin().lock())?;
            Relationships::read_snapshot(path, &draft)?.write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("browse") => {
            let table = args
                .next()
                .ok_or("expected exact table name")?
                .into_string()
                .map_err(|_| "table name must be UTF-8")?;
            let mut options = forma_data::table_viewer::Options::default();
            let mut after = None;
            while let Some(flag) = args.next() {
                let value = args
                    .next()
                    .ok_or("expected browse option value")?
                    .into_string()
                    .map_err(|_| "invalid browse option value")?;
                match flag.to_str() {
                    Some("--limit") => {
                        options.limit = value.parse().map_err(|_| "expected page row limit")?;
                    }
                    Some("--after") => {
                        after = Some(value);
                    }
                    _ => return Err("unknown browse option".into()),
                }
            }
            options.after = after.as_deref();
            browse_cli::run(&path, &table, options, &mut out)?;
        }
        Some(name @ ("backup" | "restore")) => {
            let dest = PathBuf::from(args.next().ok_or("expected new database filename")?);
            let mut limits = forma_data::database_backup::Limits::default();
            while let Some(flag) = args.next() {
                let value = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok()))
                    .ok_or("expected a positive numeric snapshot limit")?;
                match flag.to_str() {
                    Some("--max-bytes") => limits.max_bytes = value,
                    Some("--timeout-ms") => limits.timeout_ms = value,
                    _ => return Err("unknown snapshot option".into()),
                }
            }
            backup_cli::run(name, path, dest, limits, &mut out)?;
        }
        Some("compare-schema-json") => {
            let after = PathBuf::from(args.next().ok_or("expected after-database path")?);
            let mut limits = forma_data::schema_compare::Limits::default();
            while let Some(flag) = args.next() {
                let value = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok()))
                    .ok_or("expected numeric schema comparison limit")?;
                match flag.to_str() {
                    Some("--max-rows") => limits.max_rows = usize::try_from(value)?,
                    Some("--max-bytes") => limits.max_bytes = usize::try_from(value)?,
                    Some("--timeout-ms") => {
                        limits.timeout = std::time::Duration::from_millis(value)
                    }
                    _ => return Err("unknown schema comparison option".into()),
                }
            }
            let before = SqliteSession::open_read_only(path)?;
            let after = SqliteSession::open_read_only(after)?;
            forma_data::schema_compare::compare(&before, &after, limits)?.write_json(&mut out)?;
            writeln!(out)?;
        }
        Some(name @ ("compare-schema" | "plan-schema" | "validate-schema" | "apply-schema")) => {
            let reference = PathBuf::from(args.next().ok_or("expected reference database path")?);
            if args.next().is_some() {
                return Err("unexpected arguments (see --help)".into());
            }
            migration::run(name, &path, &reference, &mut out)?;
        }
        Some("er-graph") => {
            let mut limits = forma_data::er_graph::Limits::default();
            while let Some(flag) = args.next() {
                let value = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok()))
                    .ok_or("expected numeric ER graph limit")?;
                match flag.to_str() {
                    Some("--max-nodes") => limits.max_nodes = usize::try_from(value)?,
                    Some("--max-edges") => limits.max_edges = usize::try_from(value)?,
                    Some("--max-rows") => limits.max_rows = usize::try_from(value)?,
                    Some("--max-bytes") => limits.max_bytes = usize::try_from(value)?,
                    Some("--timeout-ms") => {
                        limits.timeout = std::time::Duration::from_millis(value)
                    }
                    _ => return Err("unknown ER graph option".into()),
                }
            }
            SqliteSession::open_read_only(path)?
                .er_graph(limits)?
                .write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("inspect-table") => {
            let table = args
                .next()
                .ok_or("expected exact table name")?
                .into_string()
                .map_err(|_| "table name must be UTF-8")?;
            let mut limits = forma_data::table_inspector::Limits::default();
            while let Some(flag) = args.next() {
                let value = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse::<u64>().ok()))
                    .ok_or("expected numeric table inspection limit")?;
                match flag.to_str() {
                    Some("--max-rows") => limits.max_rows = usize::try_from(value)?,
                    Some("--max-bytes") => limits.max_bytes = usize::try_from(value)?,
                    Some("--timeout-ms") => {
                        limits.timeout = std::time::Duration::from_millis(value)
                    }
                    _ => return Err("unknown table inspection option".into()),
                }
            }
            SqliteSession::open_read_only(path)?
                .inspect_table(&table, limits)?
                .write_json(&mut out)?;
            writeln!(out)?;
        }
        Some(name @ ("table-info" | "export-typed" | "import-typed")) => {
            let table = args
                .next()
                .ok_or("expected exact table name")?
                .into_string()
                .map_err(|_| "table name must be UTF-8")?;
            if name == "table-info" {
                if args.next().is_some() {
                    return Err("unexpected arguments (see --help)".into());
                }
                transfer::table_info(&path, &table, &mut out)?;
            } else {
                let csv = PathBuf::from(args.next().ok_or("expected CSV file path")?);
                if args.next().is_some() {
                    return Err("unexpected arguments (see --help)".into());
                }
                if name == "export-typed" {
                    transfer::export(&path, &table, &csv, &mut out)?;
                } else {
                    transfer::import(&path, &table, &csv, &mut out)?;
                }
            }
        }
        Some(name @ ("export-json" | "import-json")) => {
            let table = args
                .next()
                .ok_or("expected exact table name")?
                .into_string()
                .map_err(|_| "table name must be UTF-8")?;
            let json = PathBuf::from(args.next().ok_or("expected JSON file path")?);
            if args.next().is_some() {
                return Err("unexpected arguments (see --help)".into());
            }
            if name == "export-json" {
                json_transfer::export(&path, &table, &json, &mut out)?;
            } else {
                json_transfer::import(&path, &table, &json, &mut out)?;
            }
        }
        Some("complete") => {
            use forma_data::sql_completion::{Completer, Context, Prefix, DEFAULT_SUGGESTIONS};
            let mode = args
                .next()
                .ok_or("expected SQLite completion context: table or column")?;
            let table = match mode.to_str() {
                Some("table") => None,
                Some("column") => Some(
                    args.next()
                        .ok_or("column completion requires an exact table name")?
                        .into_string()
                        .map_err(|_| "completion table name must be UTF-8")?,
                ),
                _ => return Err("expected SQLite completion context: table or column".into()),
            };
            let fragment = args
                .next()
                .ok_or("expected SQLite completion identifier fragment")?
                .into_string()
                .map_err(|_| "completion prefix must be UTF-8")?;
            let prefix = Prefix::parse(&fragment)?;
            let limit = if let Some(flag) = args.next() {
                if flag != "--limit" {
                    return Err("unknown SQLite completion option".into());
                }
                let value = args
                    .next()
                    .and_then(|s| s.to_str().and_then(|s| s.parse::<usize>().ok()))
                    .ok_or("expected numeric SQLite completion limit")?;
                if args.next().is_some() {
                    return Err("unexpected SQLite completion options".into());
                }
                value
            } else {
                DEFAULT_SUGGESTIONS
            };
            let context = table
                .as_deref()
                .map_or(Context::Table, |table| Context::Column { table });
            Completer::open(path)?
                .complete(context, &prefix, limit)?
                .write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("preview-select") => {
            if args.next().as_deref().and_then(|s| s.to_str()) != Some("-") || args.next().is_some()
            {
                return Err("provide the SQLite SELECT draft via stdin (preview-select -)".into());
            }
            let mut input = Vec::new();
            io::stdin()
                .lock()
                .take((forma_data::select_builder::MAX_DRAFT_BYTES + 1) as u64)
                .read_to_end(&mut input)?;
            let draft = forma_data::select_builder::Draft::from_json(&input)?;
            let preview = if strict {
                forma_data::strict_read_only::Reader::open(path)?.preview_select(&draft)?
            } else {
                SqliteSession::open_read_only(path)?.preview_select(&draft)?
            };
            preview.write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("preview-cell") => {
            use forma_data::cell_edit::{Draft, Review, MAX_DRAFT_BYTES};
            if args.next().as_deref().and_then(|s| s.to_str()) != Some("-") || args.next().is_some()
            {
                return Err("provide the SQLite cell-edit draft via stdin (preview-cell -)".into());
            }
            let mut input = Vec::new();
            io::stdin()
                .lock()
                .take((MAX_DRAFT_BYTES + 1) as u64)
                .read_to_end(&mut input)?;
            let draft = Draft::from_json(&input)?;
            drop(input);
            Review::preview_on(path, draft)?
                .preview()
                .write_json(&mut out)?;
            writeln!(out)?;
        }
        Some("apply-cell-to-scratch") => {
            #[cfg(target_os = "linux")]
            {
                let output = PathBuf::from(args.next().ok_or("expected new scratch directory")?);
                let draft = PathBuf::from(args.next().ok_or("expected typed draft JSON file")?);
                if args.next().is_some() {
                    return Err("unexpected scratch edit arguments".into());
                }
                cell_scratch_cli::run(&path, &output, &draft, &mut out)?;
            }
            #[cfg(not(target_os = "linux"))]
            return Err(
                "scratch cell editing is supported only on selected local Linux filesystems".into(),
            );
        }
        Some("explain") => {
            let arg = args
                .next()
                .ok_or("supply a quoted SELECT argument, or - for stdin")?;
            let sql = read_sql(
                arg,
                forma_data::query_plan::MAX_PLAN_SQL_BYTES,
                "query plan SQL exceeds 64 KiB",
            )?;
            explain_cli::run(&path, &sql, &mut args, &mut out)?;
        }
        Some(name @ ("query" | "preview" | "commit")) => {
            let arg = args
                .next()
                .ok_or("supply a quoted SQL argument, or - for stdin")?;
            if args.next().is_some() {
                return Err("SQL must be one quoted argument or - for stdin".into());
            }
            let sql = read_sql(arg, MAX_SQL_BYTES, "SQL exceeds 1 MiB")?;
            if name == "query" {
                let rows = if strict {
                    forma_data::strict_read_only::Reader::open(path)?.query(&sql)?
                } else {
                    SqliteSession::open_read_only(path)?.query(&sql)?
                };
                print_page(&mut out, rows)?;
            } else {
                let mut db = SqliteSession::open_existing(path)?;
                let end = if name == "commit" {
                    TransactionEnd::Commit
                } else {
                    TransactionEnd::Rollback
                };
                let report = db.transaction(&sql, end)?;
                let outcome = match report.end {
                    TransactionEnd::Commit => "committed",
                    TransactionEnd::Rollback => "rolled back",
                };
                writeln!(
                    out,
                    "{outcome}; statements={}; row_changes={}",
                    report.statements, report.changed_rows
                )?;
            }
        }
        _ => return Err("unknown action (see --help)".into()),
    }
    out.flush()?;
    Ok(())
}

fn read_sql(arg: OsString, max_bytes: usize, oversize: &'static str) -> Result<String, Error> {
    if arg != "-" {
        let sql = arg.into_string().map_err(|_| "SQL must be UTF-8")?;
        if sql.len() > max_bytes {
            return Err(oversize.into());
        }
        return Ok(sql);
    }
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(oversize.into());
    }
    Ok(String::from_utf8(bytes)?)
}

fn print_page(out: &mut impl Write, page: ResultPage) -> io::Result<()> {
    for (i, name) in page.columns.iter().enumerate() {
        if i != 0 {
            write!(out, "\t")?;
        }
        write!(out, "{}", name.escape_debug())?;
    }
    writeln!(out)?;
    for row in page.rows {
        for (i, cell) in row.iter().enumerate() {
            if i != 0 {
                write!(out, "\t")?;
            }
            match cell {
                Cell::Null => write!(out, "NULL")?,
                Cell::Integer(n) => write!(out, "{n}")?,
                Cell::Real(n) => write!(out, "{n:?}")?,
                Cell::Text(text) => write!(out, "{text:?}")?,
                Cell::InvalidText(bytes) | Cell::Blob(bytes) => {
                    let prefix = if matches!(cell, Cell::InvalidText(_)) {
                        "TEXT-BYTES"
                    } else {
                        "X"
                    };
                    write!(out, "{prefix}'")?;
                    for byte in bytes {
                        write!(out, "{byte:02X}")?;
                    }
                    write!(out, "'")?;
                }
            }
        }
        writeln!(out)?;
    }
    if page.truncated {
        eprintln!("forma-db: result preview truncated; narrow the query or paginate with ORDER BY and LIMIT");
    }
    Ok(())
}
