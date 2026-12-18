//! Bounded, read-only catalog snapshots. Raw defaults and opaque DDL stay in
//! memory long enough to hash; none are commands or report text.
use super::{digest, Error, Result};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::time::Instant;

const MAX_OBJECTS: usize = 256;
const MAX_TABLES: usize = 64;
const MAX_PARTS: usize = 4096;
const MAX_NAME: usize = 1024;
const MAX_DDL: usize = 65_536;
type Hash = [u8; 32];

pub(super) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
pub(super) fn safe_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let compact: String = lower.chars().filter(char::is_ascii_alphanumeric).collect();
    !name.is_empty()
        && name.len() <= 120
        && name.trim() == name
        && !lower.starts_with("sqlite_")
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ' ' | '-'))
        && ![
            "password",
            "passwd",
            "secret",
            "token",
            "apikey",
            "accesskey",
            "privatekey",
            "credential",
        ]
        .iter()
        .any(|v| compact.contains(v))
}
pub(super) fn label(name: &str) -> String {
    if safe_name(name) {
        format!("{name:?}")
    } else {
        "[identifier withheld]".into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Column {
    pub name: String,
    pub declared: String,
    pub required: bool,
    pub default: Option<Hash>,
    pub pk: i64,
    pub kind: i64,
}
impl Column {
    pub fn affinity(&self, strict: bool) -> &'static str {
        let t = self.declared.to_ascii_uppercase();
        if strict && t == "ANY" {
            "ANY"
        } else if t.contains("INT") {
            "INTEGER"
        } else if ["CHAR", "CLOB", "TEXT"].iter().any(|x| t.contains(x)) {
            "TEXT"
        } else if t.is_empty() || t.contains("BLOB") {
            "BLOB"
        } else if ["REAL", "FLOA", "DOUB"].iter().any(|x| t.contains(x)) {
            "REAL"
        } else {
            "NUMERIC"
        }
    }
    pub fn simple_type(&self) -> Option<&'static str> {
        match self.declared.to_ascii_uppercase().as_str() {
            "INTEGER" => Some("INTEGER"),
            "INT" => Some("INT"),
            "TEXT" => Some("TEXT"),
            "REAL" => Some("REAL"),
            "BLOB" => Some("BLOB"),
            "NUMERIC" => Some("NUMERIC"),
            "ANY" => Some("ANY"),
            _ => None,
        }
    }
    pub fn declaration(&self) -> String {
        let dtype = self
            .simple_type()
            .expect("only a validated simple column is synthesized");
        format!(
            "{} {dtype}{}{}",
            quote(&self.name),
            if self.pk != 0 { " PRIMARY KEY" } else { "" },
            if self.required { " NOT NULL" } else { "" }
        )
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct IndexPart {
    pub cid: i64,
    pub name: Option<String>,
    pub desc: bool,
    pub collation: Option<String>,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Index {
    pub name: String,
    pub unique: bool,
    pub origin: String,
    pub partial: bool,
    pub keys: Vec<IndexPart>,
    pub opaque: Option<Hash>,
}
impl Index {
    pub fn plain(&self) -> bool {
        self.origin == "c"
            && !self.partial
            && !self.keys.is_empty()
            && self.keys.iter().all(|k| {
                k.cid >= 0
                    && k.name.as_deref().is_some_and(safe_name)
                    && k.collation.as_deref().is_some_and(|c| {
                        ["BINARY", "NOCASE", "RTRIM"]
                            .iter()
                            .any(|b| c.eq_ignore_ascii_case(b))
                    })
            })
    }
    pub fn declaration(&self, table: &str) -> String {
        let parts = self
            .keys
            .iter()
            .map(|p| {
                format!(
                    "{} COLLATE {} {}",
                    quote(p.name.as_deref().expect("validated column index")),
                    p.collation
                        .as_deref()
                        .expect("validated collation")
                        .to_ascii_uppercase(),
                    if p.desc { "DESC" } else { "ASC" }
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "CREATE {}INDEX main.{} ON {} ({parts})",
            if self.unique { "UNIQUE " } else { "" },
            quote(&self.name),
            quote(table)
        )
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Fk {
    pub id: i64,
    pub seq: i64,
    pub table: String,
    pub from: String,
    pub to: Option<String>,
    pub on_update: String,
    pub on_delete: String,
    pub match_: String,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Table {
    pub name: String,
    pub strict: bool,
    pub without_rowid: bool,
    pub columns: Vec<Column>,
    pub indexes: BTreeMap<String, Index>,
    pub foreign: Vec<Fk>,
    // Simple schemas have no unreported clauses; otherwise any raw difference
    // is classified as opaque, never guessed equivalent or synthesized.
    pub opaque: Option<Hash>,
}
impl Table {
    pub fn simple(&self) -> bool {
        self.opaque.is_none() && !self.without_rowid && safe_name(&self.name)
    }
    pub fn locator(&self) -> Option<&'static str> {
        ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|a| !self.columns.iter().any(|c| c.name.eq_ignore_ascii_case(a)))
    }
    pub fn declaration(&self) -> String {
        format!(
            "CREATE TABLE main.{} ({}){}",
            quote(&self.name),
            self.columns
                .iter()
                .map(Column::declaration)
                .collect::<Vec<_>>()
                .join(", "),
            if self.strict { " STRICT" } else { "" }
        )
    }
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Snapshot {
    pub tables: BTreeMap<String, Table>,
    pub opaque: BTreeMap<(String, String), Hash>,
}
struct Catalog {
    kind: String,
    name: String,
    table: String,
    sql: Option<String>,
}
struct Limit {
    parts: usize,
    deadline: Instant,
}
impl Limit {
    fn part(&mut self) -> Result<()> {
        self.parts += 1;
        if self.parts > MAX_PARTS || Instant::now() >= self.deadline {
            return Err(Error::Blocked("schema inspection limit exceeded"));
        }
        Ok(())
    }
}
impl Snapshot {
    pub fn load(db: &Connection, deadline: Instant) -> Result<Self> {
        let mut limit = Limit { parts: 0, deadline };
        let mut catalog = Vec::new();
        let mut stmt=db.prepare("SELECT type,name,tbl_name,sql FROM main.sqlite_schema WHERE substr(name,1,7)<>'sqlite_' ORDER BY type,name")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            limit.part()?;
            if catalog.len() == MAX_OBJECTS {
                return Err(Error::Blocked("too many SQLite schema objects"));
            }
            let item = Catalog {
                kind: r.get(0)?,
                name: r.get(1)?,
                table: r.get(2)?,
                sql: r.get(3)?,
            };
            if item.name.len() > MAX_NAME
                || item.table.len() > MAX_NAME
                || item.sql.as_ref().is_some_and(|v| v.len() > MAX_DDL)
            {
                return Err(Error::Blocked(
                    "SQLite catalog item exceeds metadata limits",
                ));
            }
            catalog.push(item);
        }
        drop(rows);
        drop(stmt);
        let mut output = Self {
            tables: BTreeMap::new(),
            opaque: BTreeMap::new(),
        };
        // PRAGMA table_list identifies normal tables versus SQLite virtual/shadow storage.
        let mut classes = BTreeMap::new();
        let mut stmt=db.prepare("SELECT name,type,wr,strict FROM pragma_table_list WHERE schema='main' AND substr(name,1,7)<>'sqlite_'")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            limit.part()?;
            let name: String = r.get(0)?;
            if name.len() > MAX_NAME {
                return Err(Error::Blocked("SQLite table name exceeds metadata limit"));
            }
            classes.insert(
                name,
                (
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, bool>(3)?,
                ),
            );
        }
        for item in &catalog {
            if item.kind == "table" {
                if let Some((kind, wr, strict)) = classes.get(&item.name) {
                    if kind == "table" {
                        if output.tables.len() == MAX_TABLES {
                            return Err(Error::Blocked(
                                "too many ordinary tables for schema comparison",
                            ));
                        }
                        let table = Table::load(db, item, *wr, *strict, &catalog, &mut limit)?;
                        output.tables.insert(item.name.clone(), table);
                        continue;
                    }
                }
            }
            if item.kind != "index" || classes.get(&item.table).is_none_or(|c| c.0 != "table") {
                output.opaque.insert(
                    (item.kind.clone(), item.name.clone()),
                    digest(item.sql.as_deref().unwrap_or("").as_bytes()),
                );
            }
        }
        Ok(output)
    }
    pub fn fingerprint(&self) -> Hash {
        digest(format!("Forma schema snapshot v1\n{self:?}").as_bytes())
    }
}
impl Table {
    fn load(
        db: &Connection,
        cat: &Catalog,
        wr: bool,
        strict: bool,
        catalog: &[Catalog],
        limit: &mut Limit,
    ) -> Result<Self> {
        let columns = read_columns(db, &cat.name, limit)?;
        let foreign = read_foreign(db, &cat.name, limit)?;
        let indexes = read_indexes(db, &cat.name, catalog, limit)?;
        let sql = cat.sql.as_deref().unwrap_or("");
        let simple = !wr
            && foreign.is_empty()
            && super::simple::matches_table(sql, &cat.name, strict, &columns);
        Ok(Self {
            name: cat.name.clone(),
            strict,
            without_rowid: wr,
            columns,
            indexes,
            foreign,
            opaque: (!simple).then(|| digest(sql.as_bytes())),
        })
    }
}
fn read_columns(db: &Connection, table: &str, limit: &mut Limit) -> Result<Vec<Column>> {
    let mut stmt=db.prepare("SELECT name,type,\"notnull\",dflt_value,pk,hidden FROM pragma_table_xinfo(?1,'main') ORDER BY cid")?;
    let mut rows = stmt.query([table])?;
    let mut cols = Vec::new();
    while let Some(r) = rows.next()? {
        limit.part()?;
        let name: String = r.get(0)?;
        let declared: String = r.get(1)?;
        let default: Option<String> = r.get(3)?;
        if name.len() > MAX_NAME
            || declared.len() > MAX_NAME
            || default.as_ref().is_some_and(|s| s.len() > MAX_DDL)
        {
            return Err(Error::Blocked("SQLite column metadata exceeds limits"));
        }
        cols.push(Column {
            name,
            declared: declared.to_ascii_uppercase(),
            required: r.get(2)?,
            default: default.as_deref().map(|s| digest(s.as_bytes())),
            pk: r.get(4)?,
            kind: r.get(5)?,
        });
    }
    Ok(cols)
}
fn read_foreign(db: &Connection, table: &str, limit: &mut Limit) -> Result<Vec<Fk>> {
    let mut stmt=db.prepare("SELECT id,seq,\"table\",\"from\",\"to\",on_update,on_delete,\"match\" FROM pragma_foreign_key_list(?1,'main') ORDER BY id,seq")?;
    let mut rows = stmt.query([table])?;
    let mut foreign = Vec::new();
    while let Some(r) = rows.next()? {
        limit.part()?;
        foreign.push(Fk {
            id: r.get(0)?,
            seq: r.get(1)?,
            table: r.get(2)?,
            from: r.get(3)?,
            to: r.get(4)?,
            on_update: r.get(5)?,
            on_delete: r.get(6)?,
            match_: r.get(7)?,
        });
    }
    Ok(foreign)
}
fn read_indexes(
    db: &Connection,
    table: &str,
    catalog: &[Catalog],
    limit: &mut Limit,
) -> Result<BTreeMap<String, Index>> {
    let mut stmt = db.prepare(
        "SELECT name,\"unique\",origin,partial FROM pragma_index_list(?1,'main') ORDER BY name",
    )?;
    let mut rows = stmt.query([table])?;
    let mut indexes = BTreeMap::new();
    while let Some(r) = rows.next()? {
        limit.part()?;
        let name: String = r.get(0)?;
        let mut keys = Vec::new();
        let mut detail=db.prepare("SELECT cid,name,\"desc\",coll FROM pragma_index_xinfo(?1,'main') WHERE key=1 ORDER BY seqno")?;
        let mut parts = detail.query([&name])?;
        while let Some(r) = parts.next()? {
            limit.part()?;
            keys.push(IndexPart {
                cid: r.get(0)?,
                name: r.get(1)?,
                desc: r.get(2)?,
                collation: r
                    .get::<_, Option<String>>(3)?
                    .map(|s| s.to_ascii_uppercase()),
            });
        }
        let mut index = Index {
            name: name.clone(),
            unique: r.get(1)?,
            origin: r.get(2)?,
            partial: r.get(3)?,
            keys,
            opaque: None,
        };
        if !index.plain() {
            index.opaque = catalog
                .iter()
                .find(|o| o.kind == "index" && o.name == name)
                .and_then(|o| o.sql.as_ref())
                .map(|s| digest(s.as_bytes()));
        }
        indexes.insert(name, index);
    }
    Ok(indexes)
}
