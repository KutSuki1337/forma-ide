//! Read-only schema comparisons and a deliberately narrow, reviewed forward-only
//! migration. The reference catalog is data and its SQL is never executed.
mod simple;
mod snapshot;

use crate::{policy::Mode, SqliteSession};
use rusqlite::{types::ValueRef, Connection, TransactionBehavior};
use sha2::{Digest, Sha256};
use snapshot::{label, quote, safe_name, Snapshot, Table};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(30);
const MAX_STEPS: usize = 256;
const MAX_CHECKED_ROWS: usize = 50_000;
const MAX_CHECKED_BYTES: usize = 32 * 1024 * 1024;

type Hash = [u8; 32];
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug)]
pub enum Error {
    Blocked(&'static str),
    Sqlite(Option<i32>),
    RollbackFailure,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocked(reason) => f.write_str(reason),
            Self::Sqlite(Some(code)) => write!(
                f,
                "SQLite rejected schema operation (code {code}); raw SQL and row values withheld"
            ),
            Self::Sqlite(None) => {
                f.write_str("SQLite rejected schema operation; raw SQL and row values withheld")
            }
            Self::RollbackFailure => f.write_str(
                "SQLite could not confirm transaction rollback; inspect the local database",
            ),
        }
    }
}
impl std::error::Error for Error {}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e.sqlite_extended_error_code())
    }
}
fn digest(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for b in bytes {
        write!(s, "{b:02x}").expect("writing to String");
    }
    s
}
fn check(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(Error::Blocked("schema operation deadline exceeded"));
    }
    Ok(())
}

/// Human-oriented structural changes only; neither rows, defaults, raw check
/// expressions, SQL definitions nor filesystem paths are returned.
pub struct SchemaDiff {
    pub changes: Vec<String>,
}
impl SchemaDiff {
    pub fn render(&self) -> String {
        if self.changes.is_empty() {
            "no schema differences".into()
        } else {
            self.changes.join("\n")
        }
    }
}

fn inspect(session: &SqliteSession, deadline: Instant) -> Result<Snapshot> {
    let tx = session.conn.unchecked_transaction()?;
    let result = Snapshot::load(&tx, deadline)?;
    tx.commit()?;
    Ok(result)
}
pub fn compare_schema(target: &SqliteSession, reference: &SqliteSession) -> Result<SchemaDiff> {
    let deadline = Instant::now() + WINDOW;
    Ok(diff(
        &inspect(target, deadline)?,
        &inspect(reference, deadline)?,
    ))
}
fn diff(target: &Snapshot, reference: &Snapshot) -> SchemaDiff {
    let mut changes = Vec::new();
    for key in target
        .tables
        .keys()
        .chain(reference.tables.keys())
        .collect::<BTreeSet<_>>()
    {
        let title = label(key);
        match (target.tables.get(key), reference.tables.get(key)) {
            (None, Some(_)) => changes.push(format!("+ table {title}")),
            (Some(_), None) => changes.push(format!("- table {title}")),
            (Some(a), Some(b)) => {
                if a.strict != b.strict || a.without_rowid != b.without_rowid {
                    changes.push(format!("~ table {title}: storage or STRICT mode"));
                }
                for name in a
                    .columns
                    .iter()
                    .chain(&b.columns)
                    .map(|c| &c.name)
                    .collect::<BTreeSet<_>>()
                {
                    let old = a.columns.iter().position(|c| c.name == *name);
                    let new = b.columns.iter().position(|c| c.name == *name);
                    let column = label(name);
                    match (old, new) {
                        (None, Some(j)) => changes.push(format!(
                            "+ column {title}.{column}: {} affinity",
                            b.columns[j].affinity(b.strict)
                        )),
                        (Some(_), None) => changes.push(format!("- column {title}.{column}")),
                        (Some(i), Some(j)) => {
                            let x = &a.columns[i];
                            let y = &b.columns[j];
                            let mut attrs = Vec::new();
                            if i != j {
                                attrs.push("column order".into());
                            }
                            if x.declared != y.declared
                                || x.affinity(a.strict) != y.affinity(b.strict)
                            {
                                attrs.push(format!(
                                    "declared type/affinity {} -> {}",
                                    x.affinity(a.strict),
                                    y.affinity(b.strict)
                                ));
                            }
                            if x.required != y.required {
                                attrs.push("NOT NULL".into());
                            }
                            if x.pk != y.pk {
                                attrs.push("PRIMARY KEY".into());
                            }
                            if x.default != y.default {
                                attrs.push("DEFAULT (expression withheld)".into());
                            }
                            if x.kind != y.kind {
                                attrs.push("generated/hidden class".into());
                            }
                            if !attrs.is_empty() {
                                changes.push(format!(
                                    "~ column {title}.{column}: {}",
                                    attrs.join(", ")
                                ));
                            }
                        }
                        (None, None) => unreachable!("column comes from either table"),
                    }
                }
                if a.foreign != b.foreign {
                    changes.push(format!(
                        "~ table {title}: FOREIGN KEY definitions or actions"
                    ));
                }
                if a.opaque != b.opaque {
                    changes.push(format!(
                        "~ table {title}: additional constraints or declaration (SQL withheld)"
                    ));
                }
                for name in a
                    .indexes
                    .keys()
                    .chain(b.indexes.keys())
                    .collect::<BTreeSet<_>>()
                {
                    let description = |i: &snapshot::Index| {
                        format!(
                            "{}{}",
                            if i.unique { "unique" } else { "non-unique" },
                            if i.partial { " partial" } else { "" }
                        )
                    };
                    let index = label(name);
                    match(a.indexes.get(name),b.indexes.get(name)){
                        (None,Some(i))=>changes.push(format!("+ index {title}.{index}: {}",description(i))),
                        (Some(_),None)=>changes.push(format!("- index {title}.{index}")),
                        (Some(x),Some(y)) if x!=y=>changes.push(format!("~ index {title}.{index}: {} -> {}; keys, collations, order or constraint",description(x),description(y))),
                        _=>{},
                    }
                }
            }
            (None, None) => unreachable!("table comes from either snapshot"),
        }
    }
    for key in target
        .opaque
        .keys()
        .chain(reference.opaque.keys())
        .collect::<BTreeSet<_>>()
    {
        if target.opaque.get(key) != reference.opaque.get(key) {
            changes.push(format!(
                "~ non-table or opaque object {} (definition withheld)",
                label(&key.1)
            ));
        }
    }
    SchemaDiff { changes }
}

struct Step {
    sql: String,
}
/// An immutable in-memory plan, tied to the exact two catalog snapshots. New
/// plans never inherit approval; there is no persisted executable plan file.
pub struct MigrationPlan {
    target: Hash,
    reference: Hash,
    steps: Vec<Step>,
    touched: BTreeSet<String>,
    blockers: Vec<String>,
    diff: SchemaDiff,
    approval: String,
}
impl MigrationPlan {
    pub fn create(target: &SqliteSession, reference: &SqliteSession) -> Result<Self> {
        let deadline = Instant::now() + WINDOW;
        let a = inspect(target, deadline)?;
        let b = inspect(reference, deadline)?;
        let mut result = Self {
            target: a.fingerprint(),
            reference: b.fingerprint(),
            steps: Vec::new(),
            touched: BTreeSet::new(),
            blockers: Vec::new(),
            diff: diff(&a, &b),
            approval: String::new(),
        };
        if a.opaque != b.opaque {
            result.blockers.push(
                "opaque objects (views, triggers or virtual structures) differ; no forward plan"
                    .into(),
            );
        }
        let mut new_indexes = Vec::new();
        for (name, old) in &a.tables {
            let Some(new) = b.tables.get(name) else {
                result.blockers.push(format!(
                    "table {} removed or renamed; never drop/rename automatically",
                    label(name)
                ));
                continue;
            };
            result.table_steps(
                old,
                new,
                &mut new_indexes,
                !a.opaque.is_empty() || !b.opaque.is_empty(),
            );
        }
        for (name, new) in &b.tables {
            if a.tables.contains_key(name) {
                continue;
            }
            if !new.simple() {
                result.blockers.push(format!(
                    "new table {} has unsupported declaration or constraints",
                    label(name)
                ));
                continue;
            }
            if !a.opaque.is_empty() || !b.opaque.is_empty() {
                result.blockers.push(format!(
                    "cannot prove dependencies of new table {} with opaque schemas present",
                    label(name)
                ));
                continue;
            }
            result.steps.push(Step {
                sql: new.declaration(),
            });
            for i in new.indexes.values() {
                if !i.plain() || !safe_name(&i.name) {
                    result.blockers.push(format!(
                        "index {} is not a supported column-only index",
                        label(&i.name)
                    ));
                } else {
                    new_indexes.push(Step {
                        sql: i.declaration(name),
                    });
                }
            }
        }
        result.steps.extend(new_indexes);
        if result.steps.len() > MAX_STEPS {
            result.blockers.push("migration exceeds step limit".into());
        }
        if result.blockers.is_empty() && !result.steps.is_empty() {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random)
                .map_err(|_| Error::Blocked("could not generate fresh approval challenge"))?;
            result.approval = format!("apply {}", hex(&random));
        }
        Ok(result)
    }
    fn table_steps(&mut self, old: &Table, new: &Table, indexes: &mut Vec<Step>, opaque: bool) {
        let name = label(&old.name);
        if old.strict != new.strict
            || old.without_rowid != new.without_rowid
            || old.foreign != new.foreign
            || old.opaque != new.opaque
            || !new.columns.starts_with(&old.columns)
        {
            self.blockers.push(format!("table {name} has removed, reordered, renamed or altered columns/constraints; automatic rewrite forbidden"));
            return;
        }
        if old.columns.len() != new.columns.len() {
            if opaque || !old.simple() || !new.simple() || old.locator().is_none() {
                self.blockers.push(format!(
                    "table {name} has unproved dependencies or storage; append not safe"
                ));
            } else {
                for c in &new.columns[old.columns.len()..] {
                    if c.required
                        || c.pk != 0
                        || c.default.is_some()
                        || c.kind != 0
                        || ["rowid", "_rowid_", "oid"]
                            .iter()
                            .any(|a| c.name.eq_ignore_ascii_case(a))
                    {
                        self.blockers.push(format!(
                            "column {name}.{} is not a plain nullable append",
                            label(&c.name)
                        ));
                    } else {
                        self.steps.push(Step {
                            sql: format!(
                                "ALTER TABLE main.{} ADD COLUMN {}",
                                quote(&old.name),
                                c.declaration()
                            ),
                        });
                        self.touched.insert(old.name.clone());
                    }
                }
            }
        }
        for (key, index) in &old.indexes {
            if new.indexes.get(key) != Some(index) {
                self.blockers.push(format!(
                    "index {name}.{} removed, renamed or altered; no automatic replacement",
                    label(key)
                ));
            }
        }
        for (key, index) in &new.indexes {
            if old.indexes.contains_key(key) {
                continue;
            }
            if !old.simple()
                || !new.simple()
                || old.locator().is_none()
                || !index.plain()
                || !safe_name(key)
            {
                self.blockers.push(format!(
                    "index {name}.{} has unsupported keys/constraints or table",
                    label(key)
                ));
            } else {
                indexes.push(Step {
                    sql: index.declaration(&old.name),
                });
                self.touched.insert(old.name.clone());
            }
        }
    }
    pub fn blocked(&self) -> bool {
        !self.blockers.is_empty()
    }
    pub fn steps(&self) -> usize {
        self.steps.len()
    }
    pub fn approval(&self) -> Option<&str> {
        (!self.approval.is_empty()).then_some(&self.approval)
    }
    pub fn render(&self) -> String {
        let mut text = format!("{}\n", self.diff.render());
        if self.blocked() {
            text.push_str("blocked; no part will be run:\n");
            for b in &self.blockers {
                text.push_str("  ");
                text.push_str(b);
                text.push('\n');
            }
            return text;
        }
        if self.steps.is_empty() {
            text.push_str("no migration needed\n");
            return text;
        }
        text.push_str(&format!(
            "schema versions: {} -> {}\n{} forward steps (review or validate before applying):\n",
            hex(&self.target[..8]),
            hex(&self.reference[..8]),
            self.steps.len()
        ));
        for (i, s) in self.steps.iter().enumerate() {
            text.push_str(&format!("{}. {};\n", i + 1, s.sql));
        }
        text
    }
    /// Executes and verifies the exact planned operations, always rolling back.
    pub fn validate(&self, target: &mut SqliteSession, reference: &SqliteSession) -> Result<usize> {
        self.execute(target, reference, false)
    }
    /// The caller must render the same plan and collect a separate human approval.
    pub fn apply(
        self,
        target: &mut SqliteSession,
        reference: &SqliteSession,
        phrase: &str,
    ) -> Result<usize> {
        if self.approval() != Some(phrase) {
            return Err(Error::Blocked("review not approved; no schema was changed"));
        }
        self.execute(target, reference, true)
    }
    fn execute(
        &self,
        target: &mut SqliteSession,
        reference: &SqliteSession,
        commit: bool,
    ) -> Result<usize> {
        if self.blocked() {
            return Err(Error::Blocked("migration plan blocked; no statements run"));
        }
        if self.steps.is_empty() {
            return Ok(0);
        }
        if !target.writable {
            return Err(Error::Blocked("migration target is not open for writing"));
        }
        let deadline = Instant::now() + WINDOW;
        let desired = inspect(reference, deadline)?;
        if desired.fingerprint() != self.reference {
            return Err(Error::Blocked(
                "reference schema changed; review a fresh plan",
            ));
        }
        let tx = target
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tested = (|| {
            let before = Snapshot::load(&tx, deadline)?;
            if before.fingerprint() != self.target {
                return Err(Error::Blocked("target schema changed; review a fresh plan"));
            }
            let unchanged = {
                let _scope = target.gate.enter_until(Mode::Read, Some(deadline));
                row_checks(&tx, &before, &self.touched, None, deadline)?
            };
            {
                let _scope = target.gate.enter_until(Mode::Write, Some(deadline));
                for step in &self.steps {
                    check(deadline)?;
                    tx.execute(&step.sql, [])?;
                }
            }
            let after = Snapshot::load(&tx, deadline)?;
            if after != desired {
                return Err(Error::Blocked(
                    "resulting catalog does not match the reviewed reference",
                ));
            }
            let observed = {
                let _scope = target.gate.enter_until(Mode::Read, Some(deadline));
                row_checks(&tx, &before, &self.touched, Some(&after), deadline)?
            };
            if observed != unchanged {
                return Err(Error::Blocked(
                    "existing data changed; migration rolled back",
                ));
            }
            if inspect(reference, deadline)?.fingerprint() != self.reference {
                return Err(Error::Blocked(
                    "reference schema changed during validation; migration rolled back",
                ));
            }
            check(deadline)
        })();
        if let Err(e) = tested {
            if !tx.is_autocommit() && tx.rollback().is_err() {
                return Err(Error::RollbackFailure);
            }
            return Err(e);
        }
        if commit {
            tx.commit()?;
        } else {
            tx.rollback().map_err(|_| Error::RollbackFailure)?;
        }
        Ok(self.steps.len())
    }
}

fn row_checks(
    db: &Connection,
    snapshot: &Snapshot,
    affected: &BTreeSet<String>,
    after: Option<&Snapshot>,
    deadline: Instant,
) -> Result<BTreeMap<String, Hash>> {
    let mut reports = BTreeMap::new();
    let (mut n, mut bytes) = (0, 0usize);
    for name in affected {
        let t = snapshot
            .tables
            .get(name)
            .ok_or(Error::Blocked("missing migration baseline"))?;
        let loc = quote(
            t.locator()
                .ok_or(Error::Blocked("cannot verify row identities"))?,
        );
        let current = after
            .and_then(|catalog| catalog.tables.get(name))
            .unwrap_or(t);
        let cols = current
            .columns
            .iter()
            .map(|c| quote(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = db.prepare(&format!(
            "SELECT {loc}, {cols} FROM main.{} ORDER BY {loc}",
            quote(name)
        ))?;
        let mut rows = stmt.query([])?;
        let mut hash = Sha256::new_with_prefix(b"Forma migration row check v1\0");
        while let Some(row) = rows.next()? {
            n += 1;
            check(deadline)?;
            if n > MAX_CHECKED_ROWS {
                return Err(Error::Blocked(
                    "migration validation exceeds row bound; no change committed",
                ));
            }
            for i in 0..=t.columns.len() {
                let (tag, data, num) = match row.get_ref(i)? {
                    ValueRef::Null => (0, None, None),
                    ValueRef::Integer(n) => (1, None, Some(n.to_le_bytes())),
                    ValueRef::Real(n) => (2, None, Some(n.to_bits().to_le_bytes())),
                    ValueRef::Text(b) => (3, Some(b), None),
                    ValueRef::Blob(b) => (4, Some(b), None),
                };
                let data = data.or(num.as_ref().map(|b| b.as_slice())).unwrap_or(&[]);
                bytes = bytes.saturating_add(9 + data.len());
                if bytes > MAX_CHECKED_BYTES {
                    return Err(Error::Blocked(
                        "migration validation exceeds data bound; no change committed",
                    ));
                }
                hash.update([tag]);
                hash.update((data.len() as u64).to_le_bytes());
                hash.update(data);
            }
            for i in t.columns.len() + 1..=current.columns.len() {
                if !matches!(row.get_ref(i)?, ValueRef::Null) {
                    return Err(Error::Blocked(
                        "appended columns changed existing rows; migration rolled back",
                    ));
                }
            }
        }
        reports.insert(name.clone(), hash.finalize().into());
    }
    Ok(reports)
}
