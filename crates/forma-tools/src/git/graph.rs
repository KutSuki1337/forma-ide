//! Bounded, anonymized parent links of one explicitly pinned local commit.
//! No ref or checkout data enters the graph, and Git never walks ancestry
//! implicitly. Read and verify immutable commit objects only for shown nodes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::path::Path;

use crate::toolchains::paths::LocalPaths;

use super::local_read::{
    hex, line, parse_object_info, Budget, ObjectKind, ReadFailure, ReadRepository,
};
use super::{input_error, parse};

pub const DEFAULT_GRAPH_LIMIT: usize = 64;
pub const MAX_GRAPH_NODES: usize = 128;
pub const MAX_GRAPH_EDGES: usize = 512;
pub const MAX_GRAPH_PARENTS: usize = 16;
const MAX_COMMIT_BYTES: usize = 128 * 1024;
const MAX_RAW_BYTES: usize = 2 * 1024 * 1024;
const MAX_BATCH_BYTES: usize = 512 * 1024;
const META_OUTPUT: usize = 64 * 1024;
const MAX_OIDS_PER_BATCH: usize = 32;
const FRAME_OVERHEAD: usize = 128;

/// Snapshot-local number, starting at 1. This is not a Git object ID.
pub type GraphSlot = u16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphParent {
    Node(GraphSlot),
    /// A locally present commit object outside the selected window. Frontier
    /// slots have their own numeric space; their parents were not inspected.
    Frontier(GraphSlot),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphEdge {
    pub child: GraphSlot,
    /// One-based order in the stored commit header (first parent is 1).
    pub order: u8,
    pub parent: GraphParent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitGraph {
    /// Visible slots are 1..=node_count, in deterministic topological order.
    /// The selected commit is always slot 1.
    pub node_count: GraphSlot,
    pub root_slots: Vec<GraphSlot>,
    pub frontier_count: GraphSlot,
    pub edges: Vec<GraphEdge>,
}

impl GitGraph {
    pub fn is_truncated(&self) -> bool {
        self.frontier_count != 0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GraphPreview {
    Snapshot(GitGraph),
    Unavailable(GraphUnavailable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GraphUnavailable {
    UnsupportedRepository,
    ToolUnavailable,
    PrivateProfileUnavailable,
    ShallowHistory,
    PartialHistory,
    CommitAbsent,
    NotACommit,
    IncompleteHistory,
    UnverifiedObjectIdentity,
    ParentLimit,
    EdgeLimit,
    ObjectLimit,
    OutputLimit,
    BudgetExceeded,
    ChangedDuringPreview,
}

impl GraphUnavailable {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedRepository => "unsupported_repository",
            Self::ToolUnavailable => "local_git_unavailable",
            Self::PrivateProfileUnavailable => "private_profile_unavailable",
            Self::ShallowHistory => "shallow_history",
            Self::PartialHistory => "partial_history",
            Self::CommitAbsent => "commit_absent_locally",
            Self::NotACommit => "not_a_commit",
            Self::IncompleteHistory => "incomplete_or_malformed_local_history",
            Self::UnverifiedObjectIdentity => "local_commit_identity_not_verified",
            Self::ParentLimit => "direct_parent_limit",
            Self::EdgeLimit => "edge_limit",
            Self::ObjectLimit => "local_object_limit",
            Self::OutputLimit => "local_git_output_limit",
            Self::BudgetExceeded => "local_graph_budget_exceeded",
            Self::ChangedDuringPreview => "local_object_store_changed",
        }
    }
}

use GraphUnavailable as Unavailable;
type Check<T> = Result<T, GraphUnavailable>;

impl From<ReadFailure> for GraphUnavailable {
    fn from(reason: ReadFailure) -> Self {
        match reason {
            ReadFailure::ToolUnavailable => Self::ToolUnavailable,
            ReadFailure::PrivateProfileUnavailable => Self::PrivateProfileUnavailable,
            ReadFailure::UnsupportedRepository => Self::UnsupportedRepository,
            ReadFailure::ShallowHistory => Self::ShallowHistory,
            ReadFailure::PartialHistory => Self::PartialHistory,
            ReadFailure::ObjectStoreLimit => Self::ObjectLimit,
            ReadFailure::WrongObjectFormat => Self::CommitAbsent,
            ReadFailure::IncompleteHistory => Self::IncompleteHistory,
            ReadFailure::RepositoryChanged => Self::ChangedDuringPreview,
            ReadFailure::BudgetExceeded => Self::BudgetExceeded,
            ReadFailure::OutputLimit => Self::OutputLimit,
        }
    }
}

/// Explicit full local SHA-1/SHA-256 commit OID, never HEAD or a revision
/// expression. A showable graph is either complete or has a verified local
/// commit lookup at every anonymous frontier slot. Frontier contents and
/// ancestry are not inspected. This is not an OS sandbox for the trusted
/// repository.
pub fn preview_graph(
    repo: impl AsRef<Path>,
    commit: &str,
    limit: usize,
) -> io::Result<GraphPreview> {
    if !(1..=MAX_GRAPH_NODES).contains(&limit) {
        return Err(input_error("Git graph limit must be between 1 and 128"));
    }
    let oid = parse::object_id(commit.as_bytes())
        .ok()
        .filter(|oid| !oid.bytes().all(|byte| byte == b'0'))
        .ok_or_else(|| input_error("select one full nonzero Git commit OID (40 or 64 hex digits)"))?
        .to_ascii_lowercase();
    let repo = std::path::absolute(repo.as_ref())?;
    Ok(match inspect(&repo, oid, limit) {
        Ok(graph) => GraphPreview::Snapshot(graph),
        Err(reason) => GraphPreview::Unavailable(reason),
    })
}

fn inspect(repo: &Path, tip: String, limit: usize) -> Check<GitGraph> {
    let budget = Budget::new();
    let local = LocalPaths::new().map_err(|_| Unavailable::UnsupportedRepository)?;
    let root = local
        .canonical_local(repo)
        .map_err(|_| Unavailable::UnsupportedRepository)?;
    let profile = ReadRepository::open(&local, &root, &budget, Some(tip.len()))?;
    let observation = observe(&profile, &budget, tip, limit);
    profile.verify_store()?;
    observation
}

struct CommitLinks {
    oid: String,
    parents: Vec<String>,
}

fn observe(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    tip: String,
    limit: usize,
) -> Check<GitGraph> {
    // FIFO, using only the immutable parent order. The size of the queue is
    // bounded by the checked edge count (no hidden git rev-list walk).
    let mut pending = VecDeque::from([tip.clone()]);
    let mut scheduled = BTreeSet::from([tip.clone()]);
    let mut commits = Vec::new();
    let mut total_edges = 0;
    let mut total_bytes = 0;
    while !pending.is_empty() && commits.len() < limit {
        budget.remaining()?;
        let count = pending
            .len()
            .min(limit - commits.len())
            .min(MAX_OIDS_PER_BATCH);
        let group: Vec<_> = pending.drain(..count).collect();
        let sizes = object_sizes(profile, budget, &tip, &group)?;
        let before = commits.len();
        let mut batch = Vec::new();
        let mut batch_bytes = 0;
        for (oid, bytes) in group.into_iter().zip(sizes) {
            let size = usize::try_from(bytes).map_err(|_| Unavailable::ObjectLimit)?;
            total_bytes = usize::checked_add(total_bytes, size).ok_or(Unavailable::ObjectLimit)?;
            if size > MAX_COMMIT_BYTES || total_bytes > MAX_RAW_BYTES {
                return Err(Unavailable::ObjectLimit);
            }
            let frame = size + FRAME_OVERHEAD;
            if batch_bytes + frame > MAX_BATCH_BYTES {
                commits_from_batch(profile, budget, &batch, &mut commits, &mut total_edges)?;
                batch.clear();
                batch_bytes = 0;
            }
            batch.push((oid, size));
            batch_bytes += frame;
        }
        commits_from_batch(profile, budget, &batch, &mut commits, &mut total_edges)?;
        for parent in commits[before..].iter().flat_map(|commit| &commit.parents) {
            if scheduled.insert(parent.clone()) {
                pending.push_back(parent.clone());
            }
        }
    }
    // A window can omit parent links, but not silently substitute a missing
    // object in the displayed boundary. Check existence/type, not its body.
    let frontier = pending.make_contiguous();
    for group in frontier.chunks(MAX_OIDS_PER_BATCH) {
        object_sizes(profile, budget, &tip, group)?;
    }
    ordered_graph(&commits, frontier)
}

fn request_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> String {
    let mut input = String::new();
    for id in ids {
        input.push_str(id);
        input.push('\n');
    }
    input
}

fn object_sizes(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    tip: &str,
    group: &[String],
) -> Check<Vec<u64>> {
    let command = profile
        .command()
        .args([
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ])
        .stdin_bytes(request_ids(group.iter().map(String::as_str)))
        .map_err(|_| Unavailable::ObjectLimit)?;
    let output = budget.object_output(command, META_OUTPUT)?;
    let body = output
        .strip_suffix(b"\n")
        .ok_or(Unavailable::IncompleteHistory)?;
    let mut rows = body.split(|&byte| byte == b'\n');
    let mut sizes = Vec::with_capacity(group.len());
    for oid in group {
        let row = rows.next().ok_or(Unavailable::IncompleteHistory)?;
        let row = parse_object_info(line(row), oid)?;
        match row {
            Some((ObjectKind::Commit, bytes)) => sizes.push(bytes),
            None if oid == tip => return Err(Unavailable::CommitAbsent),
            Some(_) if oid == tip => return Err(Unavailable::NotACommit),
            _ => return Err(Unavailable::IncompleteHistory),
        }
    }
    if rows.next().is_some() {
        return Err(Unavailable::IncompleteHistory);
    }
    Ok(sizes)
}

fn commits_from_batch(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    batch: &[(String, usize)],
    shown: &mut Vec<CommitLinks>,
    edges: &mut usize,
) -> Check<()> {
    let command = profile
        .command()
        .args(["cat-file", "--batch"])
        .stdin_bytes(request_ids(batch.iter().map(|(oid, _)| oid.as_str())))
        .map_err(|_| Unavailable::ObjectLimit)?;
    let bytes = budget.object_output(command, MAX_BATCH_BYTES)?;
    let mut rest = bytes.as_slice();
    for (oid, size) in batch {
        let header = rest
            .iter()
            .position(|&b| b == b'\n')
            .ok_or(Unavailable::IncompleteHistory)?;
        if !matches!(parse_object_info(line(&rest[..header]), oid)?, Some((ObjectKind::Commit, bytes)) if bytes == *size as u64)
        {
            return Err(Unavailable::IncompleteHistory);
        }
        rest = &rest[header + 1..];
        if rest.get(*size) != Some(&b'\n') {
            return Err(Unavailable::IncompleteHistory);
        }
        let object = &rest[..*size];
        let parents = parent_links(object, oid, profile.width)?;
        verify_identity(profile, budget, oid, object)?;
        *edges += parents.len();
        if *edges > MAX_GRAPH_EDGES {
            return Err(Unavailable::EdgeLimit);
        }
        shown.push(CommitLinks {
            oid: oid.clone(),
            parents,
        });
        rest = &rest[size + 1..];
    }
    if !rest.is_empty() {
        return Err(Unavailable::IncompleteHistory);
    }
    Ok(())
}

fn verify_identity(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    oid: &str,
    bytes: &[u8],
) -> Check<()> {
    // `cat-file`'s response ID is a lookup result, not a byte-integrity
    // check. Reuse Git's native SHA-1/SHA-256 hashing without `-w`.
    let command = profile
        .command()
        .args(["hash-object", "-t", "commit", "--no-filters", "--stdin"])
        .stdin_bytes(bytes)
        .map_err(|_| Unavailable::ObjectLimit)?;
    let output = budget.object_output(command, 256)?;
    if line(&output) != oid.as_bytes() {
        return Err(Unavailable::UnverifiedObjectIdentity);
    }
    Ok(())
}

fn parent_links(object: &[u8], oid: &str, width: usize) -> Check<Vec<String>> {
    // The raw commit is transient. Do not copy any identities, author data,
    // timestamps, signatures, or message fields into the graph model.
    let end = object
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or(Unavailable::IncompleteHistory)?;
    let mut lines = object[..end].split(|&byte| byte == b'\n').peekable();
    let tree = lines
        .next()
        .and_then(|line| line.strip_prefix(b"tree "))
        .ok_or(Unavailable::IncompleteHistory)?;
    if !physical_oid(tree, width) {
        return Err(Unavailable::IncompleteHistory);
    }
    let mut parents = Vec::new();
    while let Some(parent) = lines.peek().and_then(|line| line.strip_prefix(b"parent ")) {
        if parents.len() >= MAX_GRAPH_PARENTS {
            return Err(Unavailable::ParentLimit);
        }
        if !physical_oid(parent, width) || parent == oid.as_bytes() {
            return Err(Unavailable::IncompleteHistory);
        }
        let new = parse::object_id(parent).map_err(|_| Unavailable::IncompleteHistory)?;
        if parents.contains(&new) {
            return Err(Unavailable::IncompleteHistory);
        }
        parents.push(new);
        lines.next();
    }
    for prefix in [b"author ".as_slice(), b"committer "] {
        if lines
            .next()
            .and_then(|line| line.strip_prefix(prefix))
            .is_none_or(<[u8]>::is_empty)
        {
            return Err(Unavailable::IncompleteHistory);
        }
    }
    // Skip unsigned/signed commit extensions, permitting continuation lines
    // but no shadow tree/parent/author/committer headers outside their slot.
    let mut extra = false;
    for line in lines {
        if line.starts_with(b" ") && extra {
            continue;
        }
        let space = line
            .iter()
            .position(|&byte| byte == b' ')
            .ok_or(Unavailable::IncompleteHistory)?;
        let tag = &line[..space];
        if tag.is_empty()
            || matches!(tag, b"tree" | b"parent" | b"author" | b"committer")
            || !tag
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return Err(Unavailable::IncompleteHistory);
        }
        extra = true;
    }
    Ok(parents)
}

fn physical_oid(bytes: &[u8], width: usize) -> bool {
    hex(bytes, width) && !bytes.iter().all(|&b| b == b'0')
}

fn ordered_graph(shown: &[CommitLinks], omitted: &[String]) -> Check<GitGraph> {
    if shown.is_empty() || shown.len() > MAX_GRAPH_NODES || omitted.len() > MAX_GRAPH_EDGES {
        return Err(Unavailable::IncompleteHistory);
    }
    let location: BTreeMap<_, _> = shown
        .iter()
        .enumerate()
        .map(|(i, node)| (node.oid.as_str(), i))
        .collect();
    let frontier: BTreeSet<_> = omitted.iter().map(String::as_str).collect();
    if location.len() != shown.len()
        || frontier.len() != omitted.len()
        || frontier.iter().any(|id| location.contains_key(id))
    {
        return Err(Unavailable::IncompleteHistory);
    }
    let mut incoming = vec![0usize; shown.len()];
    let mut edge_count = 0;
    for item in shown {
        if item.parents.len() > MAX_GRAPH_PARENTS {
            return Err(Unavailable::ParentLimit);
        }
        edge_count += item.parents.len();
        if edge_count > MAX_GRAPH_EDGES {
            return Err(Unavailable::EdgeLimit);
        }
        let mut unique = BTreeSet::new();
        for parent in &item.parents {
            if !unique.insert(parent.as_str()) || parent == &item.oid {
                return Err(Unavailable::IncompleteHistory);
            }
            if let Some(&j) = location.get(parent.as_str()) {
                incoming[j] += 1;
            } else if !frontier.contains(parent.as_str()) {
                return Err(Unavailable::IncompleteHistory);
            }
        }
    }
    let mut ready: BTreeSet<_> = incoming
        .iter()
        .enumerate()
        .filter(|(_, n)| **n == 0)
        .map(|(idx, _)| idx)
        .collect();
    if ready.len() != 1 || !ready.contains(&0) {
        return Err(Unavailable::IncompleteHistory);
    }
    let mut order = Vec::with_capacity(shown.len());
    let mut slot_of = vec![0; shown.len()];
    while let Some(index) = ready.pop_first() {
        order.push(index);
        slot_of[index] = order.len() as GraphSlot;
        for parent in &shown[index].parents {
            if let Some(&j) = location.get(parent.as_str()) {
                incoming[j] = incoming[j]
                    .checked_sub(1)
                    .ok_or(Unavailable::IncompleteHistory)?;
                if incoming[j] == 0 {
                    ready.insert(j);
                }
            }
        }
    }
    if order.len() != shown.len() {
        return Err(Unavailable::IncompleteHistory);
    }
    let mut roots = Vec::new();
    let mut edges = Vec::with_capacity(edge_count);
    let mut frontier_slots = BTreeMap::new();
    for idx in order {
        let child = slot_of[idx];
        let commit = &shown[idx];
        if commit.parents.is_empty() {
            roots.push(child);
        }
        for (parent_index, parent) in commit.parents.iter().enumerate() {
            let parent = if let Some(&index) = location.get(parent.as_str()) {
                GraphParent::Node(slot_of[index])
            } else {
                let next = frontier_slots.len() as GraphSlot + 1;
                GraphParent::Frontier(*frontier_slots.entry(parent.as_str()).or_insert(next))
            };
            edges.push(GraphEdge {
                child,
                order: parent_index as u8 + 1,
                parent,
            });
        }
    }
    if frontier_slots.len() != frontier.len() {
        return Err(Unavailable::IncompleteHistory);
    }
    Ok(GitGraph {
        node_count: shown.len() as GraphSlot,
        root_slots: roots,
        frontier_count: frontier.len() as GraphSlot,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";
    const C: &str = "3333333333333333333333333333333333333333";

    fn node(oid: &str, parents: &[&str]) -> CommitLinks {
        CommitLinks {
            oid: oid.to_owned(),
            parents: parents.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    #[test]
    fn shorter_discovery_does_not_break_topological_order_or_parent_order() {
        let graph = ordered_graph(&[node(A, &[B, C]), node(B, &[]), node(C, &[B])], &[]).unwrap();
        assert_eq!(graph.root_slots, [3]);
        assert_eq!(
            graph.edges,
            [
                GraphEdge {
                    child: 1,
                    order: 1,
                    parent: GraphParent::Node(3)
                },
                GraphEdge {
                    child: 1,
                    order: 2,
                    parent: GraphParent::Node(2)
                },
                GraphEdge {
                    child: 2,
                    order: 1,
                    parent: GraphParent::Node(3)
                },
            ]
        );
    }

    #[test]
    fn cyclic_duplicate_or_uncovered_graphs_cannot_render() {
        for nodes in [
            vec![node(A, &[B]), node(B, &[C]), node(C, &[B])],
            vec![node(A, &[B, B]), node(B, &[])],
            vec![node(A, &[B]), node(C, &[])],
            vec![node(A, &[A])],
        ] {
            assert_eq!(
                ordered_graph(&nodes, &[]),
                Err(Unavailable::IncompleteHistory)
            );
        }
    }

    #[test]
    fn raw_headers_validate_parents_and_do_not_treat_body_as_links() {
        let raw = format!("tree {B}\nparent {C}\nauthor fixture\ncommitter fixture\ngpgsig synthetic\n parent example\n\nparent {B}\nignored body");
        assert_eq!(parent_links(raw.as_bytes(), A, 40).unwrap(), [C]);
        for raw in [
            format!("tree {B}\nparent {C}\nparent {C}\nauthor a\ncommitter b\n\n"),
            format!("tree {B}\nparent {A}\nauthor a\ncommitter b\n\n"),
            format!("tree {B}\nauthor a\ncommitter b\nparent {C}\n\n"),
            format!("tree {B}\nparent bogus\nauthor a\ncommitter b\n\n"),
            format!("tree {B}\n\n"),
        ] {
            assert_eq!(
                parent_links(raw.as_bytes(), A, 40),
                Err(Unavailable::IncompleteHistory)
            );
        }
    }
}
