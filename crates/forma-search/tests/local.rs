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

#[test]
fn private_preview_requires_an_unambiguous_absolute_subdirectory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::write(root.join("unicode.txt"), "prefix λ target\n").unwrap();
    let got = forma_search::search_absolute_nofollow(&root, "λ target").unwrap();
    assert_eq!(
        (
            got.matches[0].line,
            got.matches[0].column,
            got.matches[0].byte_len
        ),
        (1, 8, 9)
    );
    assert!(forma_search::search_absolute_nofollow("relative", "λ").is_err());
    assert!(forma_search::search_absolute_nofollow(root.ancestors().last().unwrap(), "λ").is_err());
    // Append raw native segments: PathBuf::join can remove dot segments
    // from a verbatim Windows base before the validation is even called.
    let mut explicit_parent = root.as_os_str().to_os_string();
    for segment in ["child", ".."] {
        explicit_parent.push(std::path::MAIN_SEPARATOR_STR);
        explicit_parent.push(segment);
    }
    assert_eq!(
        forma_search::search_absolute_nofollow(std::path::Path::new(&explicit_parent), "λ")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}

#[cfg(unix)]
#[test]
fn private_preview_refuses_selection_through_a_symlink_ancestor() {
    let temp = tempfile::tempdir().unwrap();
    let anchor = temp.path().canonicalize().unwrap();
    let real = anchor.join("real");
    std::fs::create_dir_all(real.join("child")).unwrap();
    std::fs::write(real.join("child/file.txt"), "needle").unwrap();
    let link = anchor.join("alias");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        forma_search::search_absolute_nofollow(link.join("child"), "needle")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        forma_search::search_absolute_nofollow(&link, "needle")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        forma_search::search_absolute_nofollow(real.join("child"), "needle")
            .unwrap()
            .matches
            .len(),
        1
    );
}
