use std::fs;
use std::process::Command;

#[test]
fn actual_cli_finds_unicode_offsets_without_dumping_lines() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("code.rs"), "ignored\r\nα中文 hit hit\r\n").unwrap();
    fs::write(src.join("binary.bin"), b"\x00hit").unwrap();
    fs::write(root.path().join(".env"), b"hit fixture not a credential").unwrap();
    fs::create_dir(root.path().join("target")).unwrap();
    fs::write(root.path().join("target/fixture"), b"hit").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_forma-search"))
        .arg(root.path())
        .arg("hit")
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let hits = json["matches"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["file"], "src/code.rs");
    assert_eq!(hits[0]["line"], 2);
    assert_eq!(hits[0]["column"], 5);
    assert_eq!(hits[0]["byte_offset"], 18);
    assert_eq!(hits[1]["column"], 9);
    assert!(!String::from_utf8(out.stdout).unwrap().contains("中文 hit"));
}

#[test]
fn match_limit_is_explicit() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("sample"), "a".repeat(2000)).unwrap();
    let found = forma_search::search(root.path(), "a").unwrap();
    assert!(found.limited);
    assert_eq!(found.matches.len(), 1024);
}

#[cfg(unix)]
#[test]
fn selected_root_never_follows_symlink_payloads() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("fixture"), b"isolated match").unwrap();
    symlink(outside.path(), root.path().join("linked")).unwrap();
    symlink(outside.path().join("fixture"), root.path().join("file")).unwrap();
    let found = forma_search::search(root.path(), "match").unwrap();
    assert!(found.matches.is_empty());
    assert_eq!(found.skipped, 2);
}

#[test]
fn the_file_that_exactly_fills_the_global_budget_is_still_searched() {
    let root = tempfile::tempdir().unwrap();
    let size = 4 * 1024 * 1024;
    let mut buffer = vec![b'x'; size];
    for index in 0..7 {
        fs::write(root.path().join(format!("case-{index}")), &buffer).unwrap();
    }
    buffer[size - 3..].copy_from_slice(b"END");
    fs::write(root.path().join("case-7"), &buffer).unwrap();
    fs::write(root.path().join("case-8"), b"END").unwrap();
    let found = forma_search::search(root.path(), "END").unwrap();
    assert_eq!(found.read_bytes, 32 * 1024 * 1024);
    assert!(found.limited);
    assert_eq!(found.matches.len(), 1);
    assert_eq!(found.matches[0].file, "case-7");
    assert_eq!(found.matches[0].byte_offset, size - 3);
}
