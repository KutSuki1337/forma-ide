//! Scopes distinguish host-controlled transaction boundaries from user SQL. The
//! SQLite parser supplies authorizer actions; no SQL prefix or keyword matching.
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::Connection;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Instant;

const HOST: u8 = 0;
const STEPS_PER_CHECK: i32 = 1_000;
const CHECKS_PER_OPERATION: u32 = 20_000;
#[derive(Clone, Copy)]
#[repr(u8)]
pub(super) enum Mode {
    Read = 1,
    Write = 2,
    Catalog = 3,
    SingleCell = 4,
}

/// The only prepare-time pragmas the internal catalog reader may use. They
/// take a table/index name (or list table classes), not a mutable setting.
#[derive(Clone, Copy)]
pub(super) enum CatalogPragma {
    TableList,
    TableColumns,
    IndexList,
    IndexColumns,
    ForeignKeys,
}

impl CatalogPragma {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::TableList => "table_list",
            Self::TableColumns => "table_xinfo",
            Self::IndexList => "index_list",
            Self::IndexColumns => "index_xinfo",
            Self::ForeignKeys => "foreign_key_list",
        }
    }

    fn allows(name: &str, value: Option<&str>) -> bool {
        if value.is_none() {
            return [Self::TableList.name(), "encoding", "schema_version"]
                .into_iter()
                .any(|pragma| name.eq_ignore_ascii_case(pragma));
        }
        [
            Self::TableList,
            Self::TableColumns,
            Self::IndexList,
            Self::IndexColumns,
            Self::ForeignKeys,
        ]
        .into_iter()
        .any(|value| name.eq_ignore_ascii_case(value.name()))
    }
}

struct CellTarget {
    table: String,
    column: String,
}

pub(super) struct Gate {
    cell_target: Option<CellTarget>,
    mode: AtomicU8,
    remaining: AtomicU32,
    origin: Instant,
    deadline_ns: AtomicU64,
}

impl Gate {
    pub(super) fn install(conn: &mut Connection) -> rusqlite::Result<Arc<Self>> {
        Self::install_inner(conn, None)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn install_for_scratch_cell(
        conn: &mut Connection,
        table: &str,
        column: &str,
    ) -> rusqlite::Result<Arc<Self>> {
        Self::install_inner(
            conn,
            Some(CellTarget {
                table: table.into(),
                column: column.into(),
            }),
        )
    }

    fn install_inner(
        conn: &mut Connection,
        cell_target: Option<CellTarget>,
    ) -> rusqlite::Result<Arc<Self>> {
        let gate = Arc::new(Self {
            cell_target,
            mode: AtomicU8::new(HOST),
            remaining: AtomicU32::new(0),
            origin: Instant::now(),
            deadline_ns: AtomicU64::new(u64::MAX),
        });
        let authorizer = Arc::clone(&gate);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| authorizer.authorize(ctx)))?;
        let progress = Arc::clone(&gate);
        conn.progress_handler(
            STEPS_PER_CHECK,
            Some(move || {
                progress.mode.load(Relaxed) != HOST
                    && (progress.origin.elapsed().as_nanos()
                        >= u128::from(progress.deadline_ns.load(Relaxed))
                        || progress
                            .remaining
                            .fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                            .is_err())
            }),
        )?;
        Ok(gate)
    }

    pub(super) fn enter(&self, mode: Mode) -> Scope<'_> {
        self.enter_until(mode, None)
    }

    pub(super) fn enter_until(&self, mode: Mode, deadline: Option<Instant>) -> Scope<'_> {
        self.enter_with_checks(mode, deadline, CHECKS_PER_OPERATION)
    }

    pub(super) fn enter_with_checks(
        &self,
        mode: Mode,
        deadline: Option<Instant>,
        checks: u32,
    ) -> Scope<'_> {
        self.deadline_ns.store(
            deadline.map_or(u64::MAX, |t| {
                t.saturating_duration_since(self.origin)
                    .as_nanos()
                    .min(u128::from(u64::MAX)) as u64
            }),
            Relaxed,
        );
        self.remaining
            .store(checks.min(CHECKS_PER_OPERATION), Relaxed);
        self.mode.store(mode as u8, Relaxed);
        Scope(self)
    }

    fn authorize(&self, ctx: AuthContext<'_>) -> Authorization {
        use AuthAction::*;
        let mode = self.mode.load(Relaxed);
        if mode == HOST {
            return Authorization::Allow;
        }
        if mode == Mode::SingleCell as u8 {
            let Some(target) = &self.cell_target else {
                return Authorization::Deny;
            };
            if ctx.database_name != Some("main") || ctx.accessor.is_some() {
                return Authorization::Deny;
            }
            return match ctx.action {
                Read { table_name, .. } if table_name == target.table => Authorization::Allow,
                Update {
                    table_name,
                    column_name,
                } if table_name == target.table && column_name == target.column => {
                    Authorization::Allow
                }
                _ => Authorization::Deny,
            };
        }
        if mode == Mode::Catalog as u8 {
            return match ctx.action {
                Pragma {
                    pragma_name,
                    pragma_value,
                } if ctx.database_name == Some("main")
                    && CatalogPragma::allows(pragma_name, pragma_value) =>
                {
                    Authorization::Allow
                }
                _ => Authorization::Deny,
            };
        }
        if ctx.database_name.is_some_and(|db| db != "main") {
            return Authorization::Deny;
        }
        let allowed = match ctx.action {
            Read { .. } | Select | Recursive => true,
            Function { function_name } => allowed_function(function_name),
            // No temp or virtual tables. No ATTACH, PRAGMA, VACUUM INTO, manual
            // transaction/savepoint, or unknown actions. New actions fail closed.
            Insert { .. }
            | Update { .. }
            | Delete { .. }
            | CreateTable { .. }
            | CreateIndex { .. }
            | CreateView { .. }
            | CreateTrigger { .. }
            | DropTable { .. }
            | DropIndex { .. }
            | DropView { .. }
            | DropTrigger { .. }
            | AlterTable { .. }
            | Reindex { .. }
            | Analyze { .. } => mode == Mode::Write as u8,
            _ => false,
        };
        if allowed {
            Authorization::Allow
        } else {
            Authorization::Deny
        }
    }
}

pub(super) struct Scope<'a>(&'a Gate);
impl Drop for Scope<'_> {
    fn drop(&mut self) {
        self.0.mode.store(HOST, Relaxed);
    }
}

// Only built-in functions usable without filesystem, network or host callbacks.
// This is an explicit first SQL subset; unsupported functions report an error.
fn allowed_function(name: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "abs",
        "avg",
        "char",
        "coalesce",
        "concat",
        "concat_ws",
        "count",
        "current_date",
        "current_time",
        "current_timestamp",
        "date",
        "datetime",
        "dense_rank",
        "first_value",
        "floor",
        "format",
        "glob",
        "group_concat",
        "hex",
        "ifnull",
        "iif",
        "instr",
        "json",
        "json_array",
        "json_array_length",
        "json_extract",
        "json_object",
        "json_type",
        "json_valid",
        "julianday",
        "lag",
        "last_value",
        "lead",
        "length",
        "like",
        "likelihood",
        "likely",
        "lower",
        "ltrim",
        "max",
        "min",
        "nullif",
        "octet_length",
        "printf",
        "quote",
        "random",
        "randomblob",
        "rank",
        "replace",
        "round",
        "row_number",
        "rtrim",
        "sign",
        "sqlite_version",
        "strftime",
        "string_agg",
        "substr",
        "substring",
        "sum",
        "time",
        "timediff",
        "total",
        "trim",
        "typeof",
        "unicode",
        "unixepoch",
        "unlikely",
        "upper",
        "zeroblob",
    ];
    ALLOWED.iter().any(|entry| name.eq_ignore_ascii_case(entry))
}
