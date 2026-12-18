use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn request(root: &Path, bytes: &[u8]) -> Output {
    let mut process = Command::new(env!("CARGO_BIN_EXE_forma-search"))
        .arg("--literal-stdin")
        .arg(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    process.stdin.take().unwrap().write_all(bytes).unwrap();
    process.wait_with_output().unwrap()
}
#[test]
fn private_stdin_wire_is_exact_bounded_no_sources_and_legacy_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(
        root.join("source.txt"),
        "🙂  EXACT  prefix\r\nuntouched data\nEXACT prefix",
    )
    .unwrap();
    std::fs::write(root.join("id_ed25519"), "  EXACT  synthetic content").unwrap();
    let private = request(&root, b"  EXACT  ");
    assert!(private.status.success() && private.stderr.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&private.stdout).unwrap();
    assert_eq!(json["format"], "forma-project-literal-search");
    assert_eq!(json["version"], 1);
    assert_eq!(json["matches"].as_array().unwrap().len(), 1);
    assert_eq!(json["matches"][0]["file"], "source.txt");
    assert_eq!(json["matches"][0]["line"], 1);
    assert_eq!(json["matches"][0]["column"], 2);
    assert_eq!(json["matches"][0]["byte_offset"], 4);
    assert_eq!(json["matches"][0]["byte_len"], 9);
    assert_eq!(json["skipped"], 1);
    let framed = String::from_utf8(private.stdout).unwrap();
    for absent in ["EXACT", "untouched data", "id_ed25519", "prefix"] {
        assert!(!framed.contains(absent));
    }
    let old = Command::new(env!("CARGO_BIN_EXE_forma-search"))
        .arg(&root)
        .arg("EXACT")
        .output()
        .unwrap();
    let old: serde_json::Value = serde_json::from_slice(&old.stdout).unwrap();
    assert!(old.get("format").is_none());
    assert_eq!(old["matches"].as_array().unwrap().len(), 2);
}
#[test]
fn malformed_stdin_is_generic_and_never_opens_or_echoes_a_path() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path().canonicalize().unwrap();
    for bytes in [
        b"".as_slice(),
        b"private synthetic needle\n",
        b"private synthetic needle\0",
        b"\xFF",
        &[b'x'; 1025],
    ] {
        let out = request(&root, bytes);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.stderr,
            b"forma-search: local search failed (InvalidInput); see --help\n"
        );
    }
}
