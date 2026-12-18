//! Explicit SQLite catalog completions, not a SQL parser. A caller supplies
//! one identifier fragment and the expected object kind; no SQL is accepted.
use crate::policy::Mode;
use crate::table_inspector::{self as inspector, Budget, CHECKS};
use crate::typed_csv::quote;
use crate::{read_statement, Error, Result, SqliteSession};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use rusqlite::config::DbConfig;
use serde_json::{json, Value};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MAX_PREFIX_BYTES: usize = 128;
pub const MAX_SUGGESTIONS: usize = 64;
pub const DEFAULT_SUGGESTIONS: usize = 24;
const MAX_METADATA_ROWS: usize = 4_096;
const MAX_METADATA_BYTES: usize = 512 * 1_024;
const MAX_OUTPUT_BYTES: usize = 64 * 1_024;
const DEADLINE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub enum Context<'a> {
    Table,
    Column { table: &'a str },
}
impl Context<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Table => "table",
            Self::Column { .. } => "column",
        }
    }
}

/// One identifier fragment, not a statement or the preceding editor buffer.
/// Accept an empty fragment, bare name fragment, or an unfinished/closed
/// double-quoted identifier with SQL's doubled-quote escaping.
pub struct Prefix(String);
impl Prefix {
    pub fn parse(fragment: &str) -> Result<Self> {
        const BAD_PREFIX: Error = Error::Invalid("expected one SQLite identifier fragment");
        if fragment.len() > MAX_PREFIX_BYTES {
            return Err(Error::Invalid("SQLite completion prefix exceeds 128 bytes"));
        }
        if fragment.chars().any(char::is_control) {
            return Err(BAD_PREFIX);
        }
        if let Some(after_quote) = fragment.strip_prefix('"') {
            let mut chars = after_quote.chars().peekable();
            let mut name = String::new();
            while let Some(character) = chars.next() {
                if character != '"' {
                    name.push(character);
                } else if chars.peek() == Some(&'"') {
                    chars.next();
                    name.push('"');
                } else if chars.peek().is_some() {
                    return Err(BAD_PREFIX);
                }
            }
            Ok(Self(name))
        } else {
            let mut chars = fragment.chars();
            let is_start = |ch: char| {
                ch == '_' || ch.is_ascii_alphabetic() || (!ch.is_ascii() && !ch.is_whitespace())
            };
            if chars.next().is_some_and(|ch| !is_start(ch))
                || chars.any(|ch| !is_start(ch) && !ch.is_ascii_digit() && ch != '$')
            {
                return Err(BAD_PREFIX);
            }
            Ok(Self(fragment.to_owned()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    Exact,
    AsciiExact,
    Prefix,
    AsciiPrefix,
}
impl Match {
    fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::AsciiExact => "ascii_exact",
            Self::Prefix => "prefix",
            Self::AsciiPrefix => "ascii_prefix",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub name: String,
    /// Replace the whole supplied identifier fragment with this quoted identifier.
    pub insert_text: String,
    pub quality: Match,
    pub column_kind: Option<&'static str>,
}
impl Suggestion {
    fn json(&self) -> Value {
        json!({
            "name":self.name,"insert_text":self.insert_text,"match":self.quality.name(),
            "column_kind":self.column_kind
        })
    }
}

#[derive(Debug)]
pub struct Suggestions {
    items: Vec<Suggestion>,
    truncated: bool,
    document: Vec<u8>,
}
impl Suggestions {
    pub fn items(&self) -> &[Suggestion] {
        &self.items
    }
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(&self.document)
    }
}

/// One explicitly selected, read-only database. No lookup cache persists the
/// names, and every request is based on a fresh SQLite read snapshot.
pub struct Completer {
    session: SqliteSession,
}
impl Completer {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let source = check_source(path.as_ref())?;
        let session = SqliteSession::open_read_only(source).map_err(safe_error)?;
        session
            .conn
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(|error| safe_error(error.into()))?;
        Ok(Self { session })
    }

    pub fn complete(
        &self,
        context: Context<'_>,
        prefix: &Prefix,
        limit: usize,
    ) -> Result<Suggestions> {
        if !(1..=MAX_SUGGESTIONS).contains(&limit) {
            return Err(Error::Invalid(
                "SQLite completion limit must be between 1 and 64",
            ));
        }
        if let Context::Column { table } = context {
            if !inspector::valid_table_name(table) {
                return Err(Error::Invalid(
                    "expected an exact ordinary SQLite table name",
                ));
            }
        }
        let deadline = Instant::now() + DEADLINE;
        let mut budget = Budget::bounded(MAX_METADATA_ROWS, MAX_METADATA_BYTES, deadline);
        let mut ranked = inspector::with_snapshot(&self.session, deadline, |db| {
            if matches!(context, Context::Table) {
                let _scope =
                    self.session
                        .gate
                        .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
                // Bound the objects before table_list materializes them. Query
                // catalog rows only; do not request the schema SQL column.
                let mut stmt = read_statement(db, "SELECT 1 FROM main.sqlite_schema")?;
                let mut rows = stmt.query([])?;
                while rows.next()?.is_some() {
                    budget.row()?;
                }
            }
            let _scope = self
                .session
                .gate
                .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
            let mut candidates = Vec::new();
            let folded_prefix = prefix.0.to_ascii_lowercase();
            match context {
                Context::Table => {
                    for entry in inspector::table_inventory(db, &mut budget)? {
                        if entry.class.is_some() && inspector::valid_table_name(&entry.name) {
                            add_candidate(
                                &mut candidates,
                                entry.name,
                                None,
                                &prefix.0,
                                &folded_prefix,
                            );
                        }
                    }
                }
                Context::Column { table } => {
                    let class = inspector::table_class(db, table, &mut budget)?;
                    for column in inspector::column_structure(db, table, class.width, &mut budget)?
                    {
                        if !column.info.name.is_empty() && column.kind != "unsupported_column_kind"
                        {
                            add_candidate(
                                &mut candidates,
                                column.info.name,
                                Some(column.kind),
                                &prefix.0,
                                &folded_prefix,
                            );
                        }
                    }
                }
            }
            Ok(candidates)
        })
        .map_err(safe_error)?;
        ranked.sort_unstable_by(|a, b| {
            (&a.quality, &a.folded, &a.name).cmp(&(&b.quality, &b.folded, &b.name))
        });
        let truncated = ranked.len() > limit;
        let items: Vec<_> = ranked
            .into_iter()
            .take(limit)
            .map(|entry| Suggestion {
                insert_text: quote(&entry.name),
                name: entry.name,
                quality: entry.quality,
                column_kind: entry.column_kind,
            })
            .collect();
        let document = serde_json::to_vec(&json!({
            "format":"forma-sqlite-completion","version":1,"schema":"main","context":context.name(),
            "truncated":truncated,"items":items.iter().map(Suggestion::json).collect::<Vec<_>>()
        }))
        .map_err(|_| Error::Invalid("could not encode SQLite completion metadata"))?;
        if document.len() + 1 > MAX_OUTPUT_BYTES {
            return Err(Error::Invalid("SQLite completion JSON byte limit exceeded"));
        }
        budget.check()?;
        Ok(Suggestions {
            items,
            truncated,
            document,
        })
    }
}

struct Ranked {
    name: String,
    folded: String,
    quality: Match,
    column_kind: Option<&'static str>,
}
fn add_candidate(
    results: &mut Vec<Ranked>,
    name: String,
    kind: Option<&'static str>,
    prefix: &str,
    folded_prefix: &str,
) {
    let folded = name.to_ascii_lowercase();
    let quality = if name == prefix {
        Match::Exact
    } else if folded == folded_prefix {
        Match::AsciiExact
    } else if name.starts_with(prefix) {
        Match::Prefix
    } else if folded.starts_with(folded_prefix) {
        Match::AsciiPrefix
    } else {
        return;
    };
    results.push(Ranked {
        name,
        folded,
        quality,
        column_kind: kind,
    });
}

const OPEN_ERROR: Error =
    Error::Invalid("SQLite completion requires an existing regular SQLite file");
const WAL_ERROR: Error =
    Error::Invalid("SQLite WAL completion requires existing regular WAL and SHM sidecars");
fn check_source(path: &Path) -> Result<PathBuf> {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(OPEN_ERROR);
    }
    let canonical = path.canonicalize().map_err(|_| OPEN_ERROR)?;
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let mut file =
        cap_std::fs::File::open_ambient_with(&canonical, &options, cap_std::ambient_authority())
            .map_err(|_| OPEN_ERROR)?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(OPEN_ERROR);
    }
    // The SQLite header precedes any schema/user pages. A clean WAL-mode
    // database lacking sidecars can cause SQLite to create them even with
    // READONLY flags; decline that case before opening a SQLite connection.
    let mut header = [0; 20];
    file.read_exact(&mut header).map_err(|_| OPEN_ERROR)?;
    if &header[..16] != b"SQLite format 3\0" || !matches!((header[18], header[19]), (1, 1) | (2, 2))
    {
        return Err(OPEN_ERROR);
    }
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = canonical.as_os_str().to_os_string();
        sidecar.push(suffix);
        match fs::symlink_metadata(PathBuf::from(sidecar)) {
            Ok(metadata) if metadata.is_file() => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound && header[18] == 1 => (),
            _ => return Err(WAL_ERROR),
        }
    }
    Ok(canonical)
}

fn safe_error(error: Error) -> Error {
    match error {
        Error::Io(error) => Error::Io(io::Error::from(error.kind())),
        other => inspector::safe_error(other),
    }
}
