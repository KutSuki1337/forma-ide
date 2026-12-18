use super::*;

fn entry(file: &str, line: u64, column: u64, offset: u64, n: usize) -> serde_json::Value {
    serde_json::json!({"file":file,"line":line,"column":column,"byte_offset":offset,"byte_len":n})
}
fn body(matches: Vec<serde_json::Value>, limited: bool) -> Vec<u8> {
    format!("{}\n",serde_json::json!({"format":"forma-project-literal-search","version":1,"matches":matches,"read_files":50,"read_bytes":MAX_FILE,"skipped":11,"limited":limited})).into_bytes()
}
#[test]
fn accepts_utf8_crlf_and_depth_first_component_order() {
    let v = body(
        vec![
            entry("a/member.txt", 1, 2, 2, 2),
            entry("a/member.txt", 2, 3, 7, 2),
            entry("a-.txt", 1, 1, 0, 2),
            entry("文档/λ.txt", 1, 5, 7, 2),
        ],
        true,
    );
    let mut bytes = v[..v.len() - 1].to_owned();
    bytes.extend(b"\r\n");
    let r = validate_frame(&bytes, 2).unwrap();
    assert_eq!(r.read_files, 50);
    assert_eq!(r.skipped, 11);
    assert!(r.limited);
    assert_eq!(r.matches[3].file, "文档/λ.txt");
    assert_eq!((r.matches[3].line, r.matches[3].column), (1, 5));
}
#[test]
fn never_accepts_paths_outside_the_relative_filtered_preview() {
    let invalid = [
        "/absolute.txt",
        "C:/device.txt",
        "a/../outside.txt",
        "a//skip",
        "x\\windows",
        "secrets.json",
        "a/id_rsa",
        "certs/synthetic.pem",
        ".git/config",
        "a/dist/sample",
        "a/.dot.txt",
        "trailing/",
        "line\npath",
    ];
    for x in invalid {
        assert_eq!(
            validate_frame(&body(vec![entry(x, 1, 1, 0, 1)], false), 1).err(),
            Some(Failure::Protocol)
        );
    }
}
#[test]
fn fails_closed_on_duplicate_bad_coordinates_bounds_wrong_version_and_raw_source() {
    for values in [
        vec![entry("ok", 2, 1, 0, 2)],
        vec![entry("ok", 0, 1, 0, 2)],
        vec![entry("ok", 1, 0, 0, 2)],
        vec![entry("ok", 1, 1, 0, 1)],
        vec![entry("ok", 1, 1, u64::MAX, 2)],
        vec![entry("ok", 1, 1, 0, 2), entry("ok", 1, 2, 1, 2)],
        vec![entry("left", 2, 3, 8, 2), entry("left", 1, 3, 2, 2)],
        vec![entry("b", 1, 1, 0, 2), entry("a", 1, 1, 0, 2)],
    ] {
        assert_eq!(
            validate_frame(&body(values, false), 2).err(),
            Some(Failure::Protocol)
        );
    }
    let raw = br#"{"format":"forma-project-literal-search","version":1,"matches":[{"file":"normal.txt","line":1,"column":1,"byte_offset":0,"byte_len":1,"contents":"synthetic forbidden"}],"read_files":1,"read_bytes":1,"skipped":0,"limited":false}"#;
    let with_lf = [raw.as_slice(), b"\n"].concat();
    assert!(validate_frame(&with_lf, 1).is_err());
    let wrong = String::from_utf8(body(vec![], false))
        .unwrap()
        .replace("\"version\":1", "\"version\":2");
    assert_eq!(
        validate_frame(wrong.as_bytes(), 1).err(),
        Some(Failure::Protocol)
    );
    let huge = vec![b'a'; MAX_FRAME + 1];
    assert_eq!(validate_frame(&huge, 1).err(), Some(Failure::Limits));
    let many: Vec<_> = (0..=MAX_MATCHES)
        .map(|p| entry("one.txt", 1, p as u64 + 1, p as u64, 1))
        .collect();
    assert_eq!(
        validate_frame(&body(many, true), 1).err(),
        Some(Failure::Limits)
    );
}
#[test]
fn exact_literal_and_local_selector_are_not_trimmed_or_guessing() {
    assert!(literal(" λ  "));
    assert!(literal(&"é".repeat(512)));
    for bad in ["", "a\n", "a\rb", "a\0b", &"x".repeat(1025)] {
        assert!(!literal(bad));
    }
    assert!(directory("relative").is_none());
    #[cfg(unix)]
    {
        assert!(directory("/").is_none());
        assert!(directory("/tmp/user/../project").is_none());
        assert_eq!(
            directory("/tmp/space name"),
            Some(PathBuf::from("/tmp/space name"))
        );
    }
    #[cfg(windows)]
    {
        assert!(directory(r"C:\").is_none());
        assert!(directory(r"\\server\project").is_none());
        assert_eq!(
            directory(r"C:\space name"),
            Some(PathBuf::from(r"C:\space name"))
        );
    }
}
#[test]
fn rejected_transport_does_not_display_any_raw_message() {
    let stdout = body(vec![], true);
    assert!(
        validate_result(
            RunResult {
                exit_code: Some(0),
                stdin_written: 1,
                stdout: stdout.clone(),
                ..Default::default()
            },
            1
        )
        .unwrap()
        .limited
    );
    assert_eq!(
        validate_result(
            RunResult {
                exit_code: Some(0),
                stdout,
                stdin_written: 0,
                ..Default::default()
            },
            1
        )
        .err(),
        Some(Failure::Protocol)
    );
    assert_eq!(
        validate_result(
            RunResult {
                exit_code: Some(1),
                stderr: b"forma-search: local search failed (NotADirectory); see --help\n".to_vec(),
                ..Default::default()
            },
            1
        )
        .err(),
        Some(Failure::Folder)
    );
    assert_eq!(
        validate_result(
            RunResult {
                exit_code: Some(1),
                stderr: b"invalid SECRET_SYNTHETIC echoed\n".to_vec(),
                ..Default::default()
            },
            1
        )
        .err(),
        Some(Failure::Protocol)
    );
    assert_eq!(
        validate_result(
            RunResult {
                timed_out: true,
                ..Default::default()
            },
            1
        )
        .err(),
        Some(Failure::Timeout)
    );
}
#[test]
fn old_reply_cannot_retarget_after_tab_switch_or_cancel_reopen() {
    let mut p = Panel::new(|_| {});
    let key = |tab, epoch| Key { tab, epoch };
    let msg = |tab, epoch| Reply {
        key: key(tab, epoch),
        result: validate_frame(&body(vec![], false), 1),
    };
    p.state = State::Pending;
    p.key = Some(key(2, 7));
    assert!(!p.accept(3, msg(2, 7)));
    p.close();
    assert!(!p.accept(2, msg(2, 7)));
    p.state = State::Pending;
    p.key = Some(key(2, 8));
    assert!(!p.accept(2, msg(2, 7)));
    assert!(p.accept(2, msg(2, 8)));
    assert!(!p.accept(2, msg(2, 8)));
}
