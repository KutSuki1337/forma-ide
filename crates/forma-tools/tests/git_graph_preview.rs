//! Real synthetic Git object DAGs. No user checkout, transport, or hooks.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use forma_tools::git::{
    preview_graph, GitGraph, GraphEdge, GraphParent, GraphPreview, GraphUnavailable,
};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: PathBuf,
    _dir: TempDir,
    tree: String,
}

impl Fixture {
    fn new(format: &str) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("anonymized graph fixture 例");
        fs::create_dir(&root).unwrap();
        let mut this = Self {
            root,
            _dir: dir,
            tree: String::new(),
        };
        this.git(&[
            "init",
            "--quiet",
            "--initial-branch=main",
            "--template=",
            &format!("--object-format={format}"),
        ]);
        this.git(&["config", "user.name", "SYNTHETIC_GRAPH_NAME_MARKER"]);
        this.git(&["config", "user.email", "graph-private@example.invalid"]);
        this.git(&["config", "commit.gpgsign", "false"]);
        fs::write(
            this.root.join("graph-private-content.txt"),
            b"SYNTHETIC_WORKTREE_CONTENT_MARKER\n",
        )
        .unwrap();
        this.git(&["add", "--", "graph-private-content.txt"]);
        this.tree = output_name(this.git(&["write-tree"]));
        this
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .env_clear()
            .envs(
                ["PATH", "SystemRoot", "TMP", "TEMP", "TMPDIR"]
                    .into_iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_AUTHOR_DATE", "2025-01-02T03:04:05+00:00")
            .env("GIT_COMMITTER_DATE", "2025-01-02T03:04:05+00:00")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "synthetic native Git {} ({:?})",
            args[0],
            output.status.code()
        );
        output.stdout
    }

    fn commit(&self, parents: &[&str], label: &str) -> String {
        let mut args = vec!["commit-tree", &self.tree, "-m", label];
        for parent in parents {
            args.extend(["-p", *parent]);
        }
        output_name(self.git(&args))
    }

    fn set_head(&self, oid: &str) {
        self.git(&["update-ref", "refs/heads/main", oid]);
    }

    fn preview(&self, oid: &str, limit: usize) -> GraphPreview {
        preview_graph(&self.root, oid, limit).unwrap()
    }

    fn native_parents(&self, oid: &str) -> Vec<String> {
        // Independent Git revision traversal, not the product's cat-file +
        // hash-object + raw-header walker. Check just this commit's row.
        let view = output_name(self.git(&["rev-list", "--parents", "--max-count=1", oid]));
        let mut columns = view.split(' ');
        assert_eq!(columns.next(), Some(oid));
        columns.map(str::to_owned).collect()
    }

    fn merge(&self) -> [String; 5] {
        let root = self.commit(&[], "SYNTHETIC_ROOT_SUBJECT_MARKER");
        let left = self.commit(&[&root], "SYNTHETIC_LEFT_SUBJECT_MARKER");
        let right = self.commit(&[&root], "SYNTHETIC_RIGHT_SUBJECT_MARKER");
        let merge = self.commit(
            &[&left, &right],
            "SYNTHETIC_MERGE_SUBJECT_MARKER from 192.0.2.7",
        );
        let later = self.commit(&[&merge], "SYNTHETIC_LATER_HEAD_MARKER");
        self.set_head(&later);
        [root, left, right, merge, later]
    }
}

fn output_name(data: Vec<u8>) -> String {
    String::from_utf8(data).unwrap().trim_end().to_owned()
}

fn graph(result: GraphPreview) -> GitGraph {
    match result {
        GraphPreview::Snapshot(value) => value,
        other => panic!("expected a graph, got {other:?}"),
    }
}

fn edge(child: u16, order: u8, parent: u16) -> GraphEdge {
    GraphEdge {
        child,
        order,
        parent: GraphParent::Node(parent),
    }
}

fn omitted(child: u16, order: u8, frontier: u16) -> GraphEdge {
    GraphEdge {
        child,
        order,
        parent: GraphParent::Frontier(frontier),
    }
}

fn identity(path: &Path) -> (Vec<u8>, std::time::SystemTime) {
    (
        fs::read(path).unwrap(),
        fs::metadata(path).unwrap().modified().unwrap(),
    )
}

#[test]
fn exact_pinned_merge_and_shared_root_match_native_git_without_opening_checkout() {
    let fixture = Fixture::new("sha1");
    let [root, left, right, merge, later] = fixture.merge();
    assert_eq!(
        fixture.native_parents(&merge),
        [left.clone(), right.clone()]
    );
    assert_eq!(
        fixture.native_parents(&left).as_slice(),
        std::slice::from_ref(&root)
    );
    assert_eq!(
        fixture.native_parents(&right).as_slice(),
        std::slice::from_ref(&root)
    );
    assert!(fixture.native_parents(&root).is_empty());
    assert_ne!(merge, later);
    // Replacement refs are excluded; checkout/index/hook policies cannot
    // rewrite the immutable graph. Include a malformed external config file
    // to prove that it is not interpreted in the selected repo context.
    fixture.git(&["replace", &merge, &later]);
    fixture.git(&["config", "core.fsmonitor", "./unexpected-graph-helper"]);
    fixture.git(&["config", "core.hooksPath", "hooks-not-for-graph"]);
    fixture.git(&["config", "diff.external", "./unexpected-graph-helper"]);
    fixture.git(&["config", "include.path", "../unused-graph-config"]);
    fs::write(
        fixture.root.join("unused-graph-config"),
        b"[intentionally invalid\n",
    )
    .unwrap();
    let helper = fixture.root.join("unexpected-graph-helper");
    fs::write(&helper, b"#!/bin/sh\nprintf unexpected > unexpected-ran\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let paths = [
        "graph-private-content.txt",
        ".git/HEAD",
        ".git/index",
        ".git/config",
        ".git/refs/heads/main",
        "unused-graph-config",
    ];
    let initial: Vec<_> = paths
        .iter()
        .map(|name| identity(&fixture.root.join(name)))
        .collect();
    let result = graph(fixture.preview(&merge, 8));
    assert_eq!(
        result,
        GitGraph {
            node_count: 4,
            root_slots: vec![4],
            frontier_count: 0,
            edges: vec![edge(1, 1, 2), edge(1, 2, 3), edge(2, 1, 4), edge(3, 1, 4)],
        }
    );
    assert!(!result.is_truncated());
    assert_eq!(result, graph(fixture.preview(&merge.to_uppercase(), 8)));
    let debug = format!("{result:?}");
    for private in [
        "SYNTHETIC_",
        "example.invalid",
        "192.0.2.7",
        root.as_str(),
        merge.as_str(),
        later.as_str(),
        "graph-private",
    ] {
        assert!(!debug.contains(private));
    }
    for (name, before) in paths.into_iter().zip(initial) {
        assert_eq!(identity(&fixture.root.join(name)), before);
    }
    assert!(!fixture.root.join("unexpected-ran").exists());
    assert!(!fixture.root.join(".git/index.lock").exists());
}

#[test]
fn anonymous_frontier_is_present_and_deduplicated_in_a_real_packed_sha256_dag() {
    let fixture = Fixture::new("sha256");
    let [root, left, right, merge, _] = fixture.merge();
    assert_eq!(merge.len(), 64);
    fixture.git(&["gc", "--quiet"]);
    assert_eq!(fixture.native_parents(&merge), [left, right]);
    let two = graph(fixture.preview(&merge, 2));
    assert_eq!(
        two,
        GitGraph {
            node_count: 2,
            root_slots: vec![],
            frontier_count: 2,
            edges: vec![edge(1, 1, 2), omitted(1, 2, 1), omitted(2, 1, 2)]
        }
    );
    assert!(two.is_truncated());
    let three = graph(fixture.preview(&merge, 3));
    assert_eq!(
        three,
        GitGraph {
            node_count: 3,
            root_slots: vec![],
            frontier_count: 1,
            edges: vec![
                edge(1, 1, 2),
                edge(1, 2, 3),
                omitted(2, 1, 1),
                omitted(3, 1, 1)
            ]
        }
    );
    assert_eq!(
        graph(fixture.preview(&root, 1)),
        GitGraph {
            node_count: 1,
            root_slots: vec![1],
            frontier_count: 0,
            edges: vec![]
        }
    );
    assert_eq!(
        fixture.preview(&"4a".repeat(32), 8),
        GraphPreview::Unavailable(GraphUnavailable::CommitAbsent)
    );
    assert_eq!(
        fixture.preview(&"4a".repeat(20), 8),
        GraphPreview::Unavailable(GraphUnavailable::CommitAbsent)
    );
    let blob = output_name(fixture.git(&["rev-parse", "HEAD:graph-private-content.txt"]));
    assert_eq!(
        fixture.preview(&blob, 8),
        GraphPreview::Unavailable(GraphUnavailable::NotACommit)
    );
    for malformed in ["HEAD", &merge[..12], &"0".repeat(64)] {
        assert!(preview_graph(&fixture.root, malformed, 8).is_err());
    }
    for limit in [0, 129] {
        assert!(preview_graph(&fixture.root, &merge, limit).is_err());
    }
}

#[cfg(unix)]
#[test]
fn missing_boundary_missing_visited_parent_and_replaced_loose_bytes_are_not_a_graph() {
    let fixture = Fixture::new("sha1");
    let [_, _, right, merge, later] = fixture.merge();
    let loose = |oid: &str| {
        fixture
            .root
            .join(".git/objects")
            .join(&oid[..2])
            .join(&oid[2..])
    };
    let original = loose(&right);
    let saved = fixture.root.join("saved-synthetic-object");
    fs::rename(&original, &saved).unwrap();
    for limit in [1, 8] {
        assert_eq!(
            fixture.preview(&merge, limit),
            GraphPreview::Unavailable(GraphUnavailable::IncompleteHistory)
        );
    }
    assert_eq!(
        fixture.preview(&right, 1),
        GraphPreview::Unavailable(GraphUnavailable::CommitAbsent)
    );
    // Write only to this owned disposable object store. The loose filename
    // has the right format and a valid commit header, but the wrong identity.
    fs::copy(loose(&later), &original).unwrap();
    assert_eq!(
        fixture.preview(&merge, 8),
        GraphPreview::Unavailable(GraphUnavailable::UnverifiedObjectIdentity)
    );
}

#[test]
fn real_shallow_partial_and_parent_and_edge_limits_refuse_without_a_model() {
    let fixture = Fixture::new("sha1");
    let root = fixture.commit(&[], "bounded fixture root");
    let body = fixture.root.join("synthetic-unshared-oversized-message");
    fs::write(&body, vec![b'x'; 128 * 1024 + 1]).unwrap();
    let large = output_name(fixture.git(&[
        "commit-tree",
        &fixture.tree,
        "-F",
        body.to_str().unwrap(),
        "-p",
        &root,
    ]));
    assert_eq!(
        fixture.preview(&large, 1),
        GraphPreview::Unavailable(GraphUnavailable::ObjectLimit)
    );
    let parents: Vec<_> = (0..17)
        .map(|i| fixture.commit(&[&root], &format!("fixture parent {i}")))
        .collect();
    let octopus = fixture.commit(
        &parents.iter().map(String::as_str).collect::<Vec<_>>(),
        "too many actual parents",
    );
    assert_eq!(fixture.native_parents(&octopus).len(), 17);
    assert_eq!(
        fixture.preview(&octopus, 128),
        GraphPreview::Unavailable(GraphUnavailable::ParentLimit)
    );
    let mut previous = root;
    for i in 0..34 {
        let mut links = vec![previous.as_str()];
        links.extend(parents[..15].iter().map(String::as_str));
        previous = fixture.commit(&links, &format!("bounded merge chain {i}"));
    }
    assert_eq!(
        fixture.preview(&previous, 128),
        GraphPreview::Unavailable(GraphUnavailable::EdgeLimit)
    );
    fixture.set_head(&previous);
    fs::write(fixture.root.join(".git/shallow"), format!("{previous}\n")).unwrap();
    assert_eq!(
        fixture.git(&["rev-parse", "--is-shallow-repository"]),
        b"true\n"
    );
    assert_eq!(
        fixture.preview(&previous, 8),
        GraphPreview::Unavailable(GraphUnavailable::ShallowHistory)
    );
    fs::remove_file(fixture.root.join(".git/shallow")).unwrap();
    fixture.git(&["config", "remote.synthetic.promisor", "true"]);
    assert_eq!(
        fixture.preview(&previous, 8),
        GraphPreview::Unavailable(GraphUnavailable::PartialHistory)
    );
}
