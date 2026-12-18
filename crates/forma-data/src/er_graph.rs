//! Bounded SQLite ER graph from a single read-only catalog snapshot. Resolves
//! explicitly named and implicit primary-key links only within `main`.
use crate::policy::Mode;
use crate::table_inspector::{self as inspector, Budget, ForeignKey, CHECKS};
use crate::{read_statement, Error, Result, SqliteSession};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub const MAX_GRAPH_NODES: usize = 256;
pub const MAX_GRAPH_EDGES: usize = 512;
pub const MAX_GRAPH_ROWS: usize = 4_096;
pub const MAX_GRAPH_BYTES: usize = 512 * 1_024;
pub const MAX_GRAPH_DURATION: Duration = Duration::from_secs(5);
const MIN_GRAPH_BYTES: usize = 128;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Real nodes and placeholders jointly count against this limit.
    pub max_nodes: usize,
    pub max_edges: usize,
    /// Total catalog rows, including column and FK terms, not user rows.
    pub max_rows: usize,
    /// Upper bound for catalog text and for JSON including the CLI newline.
    pub max_bytes: usize,
    pub timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_nodes: MAX_GRAPH_NODES,
            max_edges: MAX_GRAPH_EDGES,
            max_rows: MAX_GRAPH_ROWS,
            max_bytes: MAX_GRAPH_BYTES,
            timeout: MAX_GRAPH_DURATION,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeStatus {
    Present,
    Unsupported,
    Missing,
}
impl NodeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Unsupported => "unsupported",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub position: u32,
    pub declared_type: String,
    pub affinity: &'static str,
    pub not_null: bool,
    pub primary_key_position: u32,
    pub kind: &'static str,
}
impl Column {
    fn json(&self) -> Value {
        json!({
            "name":self.name,"position":self.position,"declared_type":self.declared_type,
            "affinity":self.affinity,"not_null":self.not_null,"primary_key_position":self.primary_key_position,
            "kind":self.kind
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub status: NodeStatus,
    pub strict: Option<bool>,
    pub without_rowid: Option<bool>,
    pub columns: Vec<Column>,
}
impl Node {
    fn json(&self) -> Value {
        json!({
            "id":self.id,"name":self.name,"kind":self.kind,"status":self.status.as_str(),
            "strict":self.strict,"without_rowid":self.without_rowid,
            "columns":self.columns.iter().map(Column::json).collect::<Vec<_>>()
        })
    }
    fn column(&self, name: &str) -> Option<&str> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .map(|c| c.name.as_str())
    }
    fn primary_key(&self, width: usize) -> Option<Vec<&str>> {
        let mut keys = self
            .columns
            .iter()
            .filter(|c| c.primary_key_position != 0)
            .collect::<Vec<_>>();
        keys.sort_unstable_by_key(|col| col.primary_key_position);
        (keys.len() == width
            && keys
                .iter()
                .enumerate()
                .all(|(i, c)| c.primary_key_position as usize == i + 1))
        .then(|| keys.into_iter().map(|col| col.name.as_str()).collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeStatus {
    Resolved,
    MissingTable,
    UnsupportedTable,
    UnresolvedColumns,
}
impl EdgeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Resolved => "resolved",
            Self::MissingTable => "missing_table",
            Self::UnsupportedTable => "unsupported_table",
            Self::UnresolvedColumns => "unresolved_columns",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub position: u32,
    pub declared_from: String,
    pub declared_to: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub resolution: &'static str,
}
impl Link {
    fn json(&self) -> Value {
        json!({
            "position":self.position,"declared_from":self.declared_from,"declared_to":self.declared_to,
            "from":self.from,"to":self.to,"resolution":self.resolution
        })
    }
}

/// `Resolved` means table and column anchors were found; this is not an FK
/// integrity check or validation of a parent's unique index or row contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub id: String,
    pub source: String,
    pub target: String,
    pub declared_target: String,
    pub fk_id: u32,
    pub self_relation: bool,
    pub status: EdgeStatus,
    pub on_update: String,
    pub on_delete: String,
    pub match_mode: String,
    pub columns: Vec<Link>,
}
impl Edge {
    fn json(&self) -> Value {
        json!({
            "id":self.id,"source":self.source,"target":self.target,"declared_target":self.declared_target,
            "fk_id":self.fk_id,"self_relation":self.self_relation,"status":self.status.as_str(),
            "on_update":self.on_update,"on_delete":self.on_delete,"match":self.match_mode,
            "columns":self.columns.iter().map(Link::json).collect::<Vec<_>>()
        })
    }
}

#[derive(Debug)]
pub struct Graph {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    document: Vec<u8>,
}
impl Graph {
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    pub fn edges(&self) -> &[Edge] {
        &self.edges
    }
    pub fn json(&self) -> &[u8] {
        &self.document
    }
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(self.json())
    }
}

impl SqliteSession {
    /// Full ER graph for one selected database. Fails without a partial graph
    /// if any budget or metadata invariant is exceeded. Never follows an FK
    /// name to another file or executes a query supplied by a caller.
    pub fn er_graph(&self, limits: Limits) -> Result<Graph> {
        if !(1..=MAX_GRAPH_NODES).contains(&limits.max_nodes)
            || limits.max_edges > MAX_GRAPH_EDGES
            || !(1..=MAX_GRAPH_ROWS).contains(&limits.max_rows)
            || !(MIN_GRAPH_BYTES..=MAX_GRAPH_BYTES).contains(&limits.max_bytes)
            || limits.timeout.is_zero()
            || limits.timeout > MAX_GRAPH_DURATION
        {
            return Err(Error::Invalid(
                "SQLite ER graph limits outside supported bounds",
            ));
        }
        let mut budget = Budget::bounded(
            limits.max_rows,
            limits.max_bytes,
            Instant::now() + limits.timeout,
        );
        let (nodes, edges) = inspector::with_snapshot(self, budget.deadline, |db| {
            {
                let _scope = self
                    .gate
                    .enter_with_checks(Mode::Read, Some(budget.deadline), CHECKS);
                // Bound the schema before SQLite materializes table_list. No
                // schema definition, default or user value is requested here.
                let mut stmt = read_statement(db, "SELECT 1 FROM main.sqlite_schema")?;
                let mut rows = stmt.query([])?;
                while rows.next()?.is_some() {
                    budget.row()?;
                }
            }
            let _scope = self
                .gate
                .enter_with_checks(Mode::Catalog, Some(budget.deadline), CHECKS);
            build(db, &mut budget, limits)
        })
        .map_err(inspector::safe_error)?;
        budget.check()?;
        let document = serde_json::to_vec(&json!({
            "format":"forma-sqlite-er-graph","version":1,"schema":"main",
            "coverage":"declared_relationships_only",
            "nodes":nodes.iter().map(Node::json).collect::<Vec<_>>(),
            "edges":edges.iter().map(Edge::json).collect::<Vec<_>>()
        }))
        .map_err(|_| Error::Invalid("could not encode SQLite ER graph"))?;
        if document.len() + 1 > limits.max_bytes {
            return Err(Error::Invalid("SQLite ER graph byte limit exceeded"));
        }
        budget.check()?;
        Ok(Graph {
            nodes,
            edges,
            document,
        })
    }
}

const BAD_GRAPH: Error = Error::Invalid("unexpected SQLite ER graph metadata");
const NODE_LIMIT: Error = Error::Invalid("SQLite ER graph node limit exceeded");
const EDGE_LIMIT: Error = Error::Invalid("SQLite ER graph edge limit exceeded");

fn build(
    db: &rusqlite::Connection,
    budget: &mut Budget,
    limits: Limits,
) -> Result<(Vec<Node>, Vec<Edge>)> {
    let roster = inspector::table_inventory(db, budget)?;
    if roster.len() > limits.max_nodes {
        return Err(NODE_LIMIT);
    }
    // SQLite resolves ASCII case insensitively while retaining Unicode spelling.
    let mut nodes = BTreeMap::new();
    let mut keys = BTreeMap::new();
    let mut edge_count = 0;
    for inspector::CatalogTable { name, kind, class } in roster {
        let id = format!("main:{name}");
        let folded = name.to_ascii_lowercase();
        if keys.insert(folded, id.clone()).is_some() {
            return Err(BAD_GRAPH);
        }
        let mut node = Node {
            id: id.clone(),
            name,
            kind,
            status: NodeStatus::Unsupported,
            strict: None,
            without_rowid: None,
            columns: Vec::new(),
        };
        let mut references = Vec::new();
        if let Some(class) = class {
            node.status = NodeStatus::Present;
            node.strict = Some(class.strict);
            node.without_rowid = Some(class.without_rowid);
            node.columns = inspector::column_structure(db, &node.name, class.width, budget)?
                .into_iter()
                .map(|c| {
                    let affinity = c.info.affinity(class.strict);
                    Column {
                        name: c.info.name,
                        position: c.position,
                        declared_type: c.info.declared_type,
                        affinity,
                        not_null: c.info.not_null,
                        primary_key_position: c.info.primary_key_position,
                        kind: c.kind,
                    }
                })
                .collect();
            references = inspector::foreign_keys(db, &node.name, budget)?;
            edge_count += references.len();
            if edge_count > limits.max_edges {
                return Err(EDGE_LIMIT);
            }
        }
        nodes.insert(id, (node, references));
    }
    // Draw explicit placeholder nodes for unavailable references, choosing a
    // deterministic spelling if several declarations refer to the same name.
    let mut absent = BTreeMap::<String, String>::new();
    for (_, refs) in nodes.values() {
        for fk in refs {
            let folded = fk.references_table.to_ascii_lowercase();
            if !keys.contains_key(&folded) {
                absent
                    .entry(folded)
                    .and_modify(|name| {
                        if fk.references_table < *name {
                            name.clone_from(&fk.references_table);
                        }
                    })
                    .or_insert_with(|| fk.references_table.clone());
            }
        }
    }
    if nodes.len() + absent.len() > limits.max_nodes {
        return Err(NODE_LIMIT);
    }
    for (folded, name) in absent {
        let system = inspector::system_name(&name);
        let id = format!(
            "{}:{folded}",
            if system { "unsupported" } else { "missing" }
        );
        keys.insert(folded, id.clone());
        nodes.insert(
            id.clone(),
            (
                Node {
                    id,
                    name,
                    kind: if system {
                        "system_reference"
                    } else {
                        "missing_table"
                    },
                    status: if system {
                        NodeStatus::Unsupported
                    } else {
                        NodeStatus::Missing
                    },
                    strict: None,
                    without_rowid: None,
                    columns: Vec::new(),
                },
                Vec::new(),
            ),
        );
    }
    let mut edges = Vec::with_capacity(edge_count);
    // BTreeMap node IDs lexicographic; inspector FKs sorted by native ID.
    for (source, refs) in nodes.values() {
        for key in refs {
            budget.check()?;
            let id = keys
                .get(&key.references_table.to_ascii_lowercase())
                .ok_or(BAD_GRAPH)?;
            let target = &nodes.get(id).ok_or(BAD_GRAPH)?.0;
            edges.push(edge(source, target, key));
        }
    }
    Ok((nodes.into_values().map(|(node, _)| node).collect(), edges))
}

fn edge(source: &Node, target: &Node, key: &ForeignKey) -> Edge {
    let static_status = match target.status {
        NodeStatus::Present => EdgeStatus::Resolved,
        NodeStatus::Missing => EdgeStatus::MissingTable,
        NodeStatus::Unsupported => EdgeStatus::UnsupportedTable,
    };
    let primary_key = (target.status == NodeStatus::Present
        && key.columns.iter().any(|c| c.to.is_none()))
    .then(|| target.primary_key(key.columns.len()))
    .flatten();
    let mut status = static_status;
    let columns = key
        .columns
        .iter()
        .map(|part| {
            let from = source.column(&part.from);
            let (resolution, to) = match target.status {
                NodeStatus::Missing => ("missing_table", None),
                NodeStatus::Unsupported => ("unsupported_table", None),
                NodeStatus::Present if from.is_none() => ("missing_source_column", None),
                NodeStatus::Present => match part.to.as_deref() {
                    Some(name) => target
                        .column(name)
                        .map_or(("missing_target_column", None), |col| {
                            ("explicit", Some(col))
                        }),
                    None => primary_key
                        .as_ref()
                        .and_then(|pk| pk.get(part.position as usize).copied())
                        .map_or(("implicit_primary_key_unavailable", None), |col| {
                            ("implicit_primary_key", Some(col))
                        }),
                },
            };
            if static_status == EdgeStatus::Resolved && to.is_none() {
                status = EdgeStatus::UnresolvedColumns;
            }
            Link {
                position: part.position,
                declared_from: part.from.clone(),
                declared_to: part.to.clone(),
                from: from.map(str::to_owned),
                to: to.map(str::to_owned),
                resolution,
            }
        })
        .collect();
    Edge {
        id: format!("fk:{}:{}", source.id, key.id),
        source: source.id.clone(),
        target: target.id.clone(),
        declared_target: key.references_table.clone(),
        fk_id: key.id,
        self_relation: source.id == target.id,
        status,
        on_update: key.on_update.clone(),
        on_delete: key.on_delete.clone(),
        match_mode: key.match_mode.clone(),
        columns,
    }
}
