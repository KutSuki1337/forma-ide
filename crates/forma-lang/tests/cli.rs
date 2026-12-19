use serde_json::Value;
use std::{
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

fn cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_forma-lang"))
}
fn out(args: &[&OsStr]) -> Output {
    cmd().args(args).output().unwrap()
}
fn json(o: Output) -> Value {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}
fn sample(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}
struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..50 {
            let p = std::env::temp_dir().join(format!(
                "forma-lang-test-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            if fs::create_dir(&p).is_ok() {
                return Self(p);
            }
        }
        panic!("cannot create test directory")
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[test]
fn user_commands_report_real_registry_symbols_and_lookup_results() {
    let langs = json(out(&["languages".as_ref()]));
    let entries = langs["languages"].as_array().unwrap();
    assert_eq!(entries.len(), 6);
    for language in ["javascript", "typescript", "c", "cpp"] {
        let entry = entries.iter().find(|e| e["id"] == language).unwrap();
        assert_eq!(entry["features"], serde_json::json!(["lexical-highlight"]));
        assert!(entry["parser"].as_str().unwrap().starts_with("none"));
    }
    for (file, qualified, short) in [
        ("outline.rs", "дом::Окно::рисуй", "рисуй"),
        ("outline.py", "Окно.рисуй", "рисуй"),
    ] {
        let file = sample(file);
        let f = file.as_os_str();
        let s = json(out(&["symbols".as_ref(), f]));
        assert!(s["symbols"].as_array().unwrap().len() > 4);
        assert_eq!(s["diagnostics"].as_array().unwrap().len(), 0);
        let r = json(out(&["goto".as_ref(), f, qualified.as_ref()]));
        assert_eq!(r["lookup"]["status"], "found");
        assert_eq!(r["lookup"]["symbol"]["qualified"], qualified);
        let r = json(out(&["goto".as_ref(), f, short.as_ref()]));
        assert_eq!(r["lookup"]["status"], "ambiguous");
        assert_eq!(r["lookup"]["candidates"].as_array().unwrap().len(), 2);
        let r = json(out(&["goto".as_ref(), f, "_absent".as_ref()]));
        assert_eq!(r["lookup"]["status"], "not_found");
    }
}
#[test]
fn cli_file_input_is_read_only_normalizes_utf16_mixed_eols_and_never_executes() {
    let dir = Tmp::new();
    let path = dir.0.join("buffer.py");
    let marker = dir.0.join("unexpected");
    let source = "open('unexpected','w').close()\r\n# Ω\rdef café():\n    pass";
    let mut raw = vec![0xff, 0xfe];
    for w in source.encode_utf16() {
        raw.extend(w.to_le_bytes());
    }
    fs::write(&path, &raw).unwrap();
    let r = json(
        cmd()
            .current_dir(&dir.0)
            .arg("goto")
            .arg(&path)
            .arg("café")
            .output()
            .unwrap(),
    );
    assert_eq!(r["lookup"]["status"], "found");
    let name = &r["lookup"]["symbol"]["name_range"];
    assert_eq!(name["start"]["line"], 3);
    assert_eq!(name["start"]["column"], 5);
    assert_eq!(
        name["start"]["byte"],
        source
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .find("café")
            .unwrap()
    );
    assert_eq!(fs::read(path).unwrap(), raw);
    assert!(!marker.exists());
}
#[test]
fn stdin_unsaved_buffer_diagnostics_and_unsupported_path() {
    let mut child = cmd()
        .args(["analyze-stdin", "python"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("class 你好:\n    pass\n".as_bytes())
        .unwrap();
    let r = json(child.wait_with_output().unwrap());
    assert_eq!(r["symbols"][0]["name"], "你好");
    let t = Tmp::new();
    let path = t.0.join("bad.py");
    fs::write(&path, "def ok(): pass\ndef nope(:\n").unwrap();
    let r = json(out(&["diagnostics".as_ref(), path.as_os_str()]));
    assert_eq!(r["diagnostics"][0]["range"]["start"]["line"], 2);
    let r = json(out(&["goto".as_ref(), path.as_os_str(), "ok".as_ref()]));
    assert_eq!(r["lookup"]["status"], "parse_error");
    let unsupported = t.0.join("unknown.xyz");
    fs::write(&unsupported, "not code").unwrap();
    assert!(!out(&["symbols".as_ref(), unsupported.as_os_str()])
        .status
        .success());
}

#[test]
fn lexical_worker_protocol_from_stdin_and_mixed_eol_file_matches_normalized_bytes() {
    let temp = Tmp::new();
    let path = temp.0.join("色.py");
    let input = "# 文\r\n值 = \"# not comment\"\r";
    let mut raw = vec![0xff, 0xfe];
    for w in input.encode_utf16() {
        raw.extend(w.to_le_bytes());
    }
    fs::write(&path, &raw).unwrap();
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let file = json(out(&["highlight".as_ref(), path.as_os_str()]));
    let mut child = cmd()
        .args(["highlight-stdin", "python"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(normalized.as_bytes())
        .unwrap();
    let stdin = json(child.wait_with_output().unwrap());
    assert_eq!(file, stdin);
    assert_eq!(file["schema_version"], 1);
    assert_eq!(file["source_bytes"], normalized.len());
    assert_eq!(file["coordinate_system"], "normalized-utf8-bytes;half-open");
    assert_eq!(file["complete"], true);
    let a = file["spans"].as_array().unwrap();
    assert_eq!(a.iter().filter(|s| s["kind"] == "comment").count(), 1);
    let s = a.iter().find(|x| x["kind"] == "string").unwrap();
    assert_eq!(
        &normalized[s["start"].as_u64().unwrap() as usize..s["end"].as_u64().unwrap() as usize],
        "\"# not comment\""
    );
    assert_eq!(fs::read(path).unwrap(), raw);
}

#[test]
fn file_and_stdin_folds_share_protocol_and_mixed_eol_utf16_coordinates() {
    use forma_text::Document;
    for (name, lang, le) in [("folds.rs", "rust", true), ("folds.py", "python", false)] {
        let doc = Document::from_bytes(&fs::read(sample(name)).unwrap()).unwrap();
        let normal = doc.text().trim_end_matches('\n').to_owned();
        let mut disk = String::new();
        for (i, line) in normal.split_inclusive('\n').enumerate() {
            if let Some(line) = line.strip_suffix('\n') {
                disk.push_str(line);
                disk.push_str(["\r\n", "\r", "\n"][i % 3]);
            } else {
                disk.push_str(line);
            }
        }
        let mut raw = if le {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        for word in disk.encode_utf16() {
            raw.extend(if le {
                word.to_le_bytes()
            } else {
                word.to_be_bytes()
            });
        }
        let temp = Tmp::new();
        let path = temp.0.join(name);
        fs::write(&path, &raw).unwrap();
        let disk_result = json(out(&["folds".as_ref(), path.as_os_str()]));
        let mut child = cmd()
            .args(["folds-stdin", lang])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(normal.as_bytes())
            .unwrap();
        let stdin_result = json(child.wait_with_output().unwrap());
        assert_eq!(disk_result, stdin_result);
        assert_eq!(stdin_result["schema_version"], 1);
        assert_eq!(stdin_result["source_bytes"], normal.len());
        assert_eq!(
            stdin_result["coordinate_system"],
            "normalized-utf8-bytes;half-open;one-based-inclusive-lines"
        );
        assert_eq!(stdin_result["complete"], true);
        assert!(stdin_result["ranges"].as_array().unwrap().len() > 6);
        assert_eq!(fs::read(path).unwrap(), raw);
    }
}

#[test]
fn fold_worker_will_not_run_python_even_when_the_lexical_scan_is_partial() {
    let dir = Tmp::new();
    let path = dir.0.join("fold.py");
    let payload =
        "def real():\n    open('must_not_exist','w').close()\nnever = None\nraw = \"\"\"unclosed";
    fs::write(&path, payload).unwrap();
    let mut p = cmd();
    p.current_dir(&dir.0).arg("folds").arg(&path);
    let answer = json(p.output().unwrap());
    assert_eq!(answer["complete"], false);
    assert_eq!(answer["diagnostics"][0]["code"], "PY-FOLD-LEXICAL");
    assert_eq!(answer["ranges"].as_array().unwrap().len(), 1);
    assert!(!dir.0.join("must_not_exist").exists());
    assert_eq!(fs::read(&path).unwrap(), payload.as_bytes());
}

#[test]
fn ecma_worker_matches_utf16_mixed_eol_file_without_executing_or_claiming_structure() {
    let dir = Tmp::new();
    for (name, lang, le) in [
        ("看.mjs", "javascript", true),
        ("看.cts", "typescript", false),
    ] {
        let file = dir.0.join(name);
        let physical = "// 文\r\nimport('node:fs').then(fs => fs.writeFileSync('must-not-exist', 'unexpected'));\rconst π = `猫🙂 ${0xFFn}`;\n";
        let mut raw = if le { vec![255, 254] } else { vec![254, 255] };
        for w in physical.encode_utf16() {
            raw.extend(if le { w.to_le_bytes() } else { w.to_be_bytes() });
        }
        fs::write(&file, &raw).unwrap();
        let answer = json(
            cmd()
                .current_dir(&dir.0)
                .arg("highlight")
                .arg(&file)
                .output()
                .unwrap(),
        );
        let mut child = cmd()
            .args(["highlight-stdin", lang])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let logical = physical.replace("\r\n", "\n").replace('\r', "\n");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(logical.as_bytes())
            .unwrap();
        assert_eq!(answer, json(child.wait_with_output().unwrap()));
        assert_eq!(answer["language"], lang);
        assert_eq!(answer["schema_version"], 1);
        assert_eq!(answer["source_bytes"], logical.len());
        assert_eq!(answer["complete"], true);
        assert_eq!(
            answer["coordinate_system"],
            "normalized-utf8-bytes;half-open"
        );
        for word in ["symbols", "diagnostics", "folds"] {
            let r = out(&[word.as_ref(), file.as_os_str()]);
            assert!(!r.status.success());
            assert!(r.stdout.is_empty());
        }
        for command in ["analyze-stdin", "folds-stdin"] {
            let got = cmd().args([command, lang]).output().unwrap();
            assert!(!got.status.success());
            assert!(got.stdout.is_empty());
        }
        assert_eq!(fs::read(&file).unwrap(), raw);
    }
    assert!(!dir.0.join("must-not-exist").exists());
    for name in ["view.jsx", "view.tsx"] {
        let file = dir.0.join(name);
        fs::write(&file, "const view = <Foo/>").unwrap();
        let r = out(&["highlight".as_ref(), file.as_os_str()]);
        assert!(!r.status.success());
        assert!(r.stdout.is_empty());
    }
}

#[test]
fn ecma_legacy_codepages_need_explicit_decode_and_plain_fallback_has_no_spans() {
    use forma_text::{Document, Encoding};
    let t = Tmp::new();
    struct Sample {
        name: &'static str,
        language: &'static str,
        encoding: Encoding,
        raw: &'static [u8],
        expected: &'static str,
        identifier: &'static str,
    }
    let cases = [
        Sample {
            name: "legacy.js",
            language: "javascript",
            encoding: Encoding::Windows1251,
            raw: b"// \xf0\xf3\xf1\r\nconst \xe8\xec\xff = '\xb8\xe6';\r",
            expected: "// рус\nconst имя = 'ёж';\n",
            identifier: "имя",
        },
        Sample {
            name: "legacy.ts",
            language: "typescript",
            encoding: Encoding::Windows1252,
            raw: b"// \x80\rconst caf\xe9: string = '\xf1';\r\n",
            expected: "// €\nconst café: string = 'ñ';\n",
            identifier: "café",
        },
    ];
    for Sample {
        name,
        language,
        encoding,
        raw,
        expected,
        identifier,
    } in cases
    {
        let path = t.0.join(name);
        fs::write(&path, raw).unwrap();
        // A raw legacy buffer has no authority to make the worker guess ANSI.
        // An explicitly decoded ordinary editor may send normalized UTF-8.
        let unavailable = out(&["highlight".as_ref(), path.as_os_str()]);
        assert!(!unavailable.status.success() && unavailable.stdout.is_empty());
        let logical = Document::open_with_encoding(&path, encoding)
            .unwrap()
            .text();
        assert_eq!(logical, expected);
        let mut job = cmd()
            .args(["highlight-stdin", language])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        job.stdin
            .take()
            .unwrap()
            .write_all(logical.as_bytes())
            .unwrap();
        let answer = json(job.wait_with_output().unwrap());
        assert_eq!(answer["complete"], true);
        let start = logical.find(identifier).unwrap();
        assert!(answer["spans"].as_array().unwrap().iter().any(|span| {
            span["kind"] == "identifier"
                && span["start"] == start
                && span["end"] == start + identifier.len()
        }));
        assert_eq!(fs::read(path).unwrap(), raw);
    }
    let unsupported = t.0.join("source.txt");
    fs::write(&unsupported, "const txt = `no implicit JS election`;").unwrap();
    let plain = out(&["highlight".as_ref(), unsupported.as_os_str()]);
    assert!(!plain.status.success());
    assert!(plain.stdout.is_empty());
    for unknown in ["text", "jsx", "tsx"] {
        let unsupported = cmd().args(["highlight-stdin", unknown]).output().unwrap();
        assert!(!unsupported.status.success() && unsupported.stdout.is_empty());
    }
}

#[test]
fn c_family_worker_is_lexical_only_and_uses_normalized_utf16_file_bytes() {
    let t = Tmp::new();
    for (name, language, is_le) in [("看.c", "c", true), ("看.HPP", "cpp", false)] {
        let file = t.0.join(name);
        let physical = "// 末\r\n#include \"this_header_is_deliberately_absent.h\"\rco\\\r\nns\\\rt int café = 31;\n";
        let logical = physical.replace("\r\n", "\n").replace('\r', "\n");
        let mut raw = if is_le {
            vec![255, 254]
        } else {
            vec![254, 255]
        };
        for w in physical.encode_utf16() {
            raw.extend(if is_le {
                w.to_le_bytes()
            } else {
                w.to_be_bytes()
            });
        }
        fs::write(&file, &raw).unwrap();
        let file_reply = json(out(&["highlight".as_ref(), file.as_os_str()]));
        assert_eq!(file_reply["schema_version"], 1);
        assert_eq!(file_reply["language"], language);
        assert_eq!(file_reply["source_bytes"], logical.len());
        assert_eq!(
            file_reply["coordinate_system"],
            "normalized-utf8-bytes;half-open"
        );
        assert_eq!(file_reply["complete"], true);
        let mut child = cmd()
            .args(["highlight-stdin", language])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(logical.as_bytes())
            .unwrap();
        assert_eq!(file_reply, json(child.wait_with_output().unwrap()));
        let split = logical.find("co\\\nns\\\nt").unwrap();
        assert!(file_reply["spans"].as_array().unwrap().iter().any(|span| {
            span["kind"] == "keyword" && span["start"] == split && span["end"] == split + 9
        }));
        let p = logical.find("café").unwrap();
        assert!(file_reply["spans"].as_array().unwrap().iter().any(|span| {
            span["kind"] == "identifier" && span["start"] == p && span["end"] == p + "café".len()
        }));
        for word in ["symbols", "diagnostics", "folds"] {
            let denied = out(&[word.as_ref(), file.as_os_str()]);
            assert!(!denied.status.success());
            assert!(denied.stdout.is_empty());
        }
        for command in ["analyze-stdin", "folds-stdin"] {
            let denied = cmd().args([command, language]).output().unwrap();
            assert!(!denied.status.success() && denied.stdout.is_empty());
        }
        assert_eq!(fs::read(file).unwrap(), raw);
    }
    for name in ["maybe.h", "legacy.C"] {
        let file = t.0.join(name);
        fs::write(&file, "int x = 1;").unwrap();
        let plain = out(&["highlight".as_ref(), file.as_os_str()]);
        assert!(!plain.status.success() && plain.stdout.is_empty());
    }
    assert!(!t.0.join("this_header_is_deliberately_absent.h").exists());
}

fn with_snapshot(args: &[&str], snapshot: &[u8], dir: &Path) -> Output {
    let mut child = cmd()
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(snapshot).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn definition_stdin_uses_the_current_snapshot_and_does_not_execute_or_read_a_path() {
    let dir = Tmp::new();
    let marker = dir.0.join("must-not-exist");
    let source = "open('must-not-exist', 'w').close()\ndef f(arg):\n    note = '猫🙂'; computed = arg + 1\n    return computed";
    let query = source.rfind("computed").unwrap();
    let bound = source.find("computed").unwrap();
    let output = with_snapshot(
        &["definition-stdin", "python", &query.to_string()],
        source.as_bytes(),
        &dir.0,
    );
    assert!(output.stderr.is_empty());
    assert!(output.stdout.len() < 1024 && output.stdout.ends_with(b"\n"));
    let reply = json(output);
    assert_eq!(
        reply,
        serde_json::json!({
            "schema_version": 1,
            "language": "python",
            "coordinate_system": "normalized-utf8-bytes;half-open",
            "source_bytes": source.len(),
            "query_byte": query,
            "result": {
              "status": "found", "binding": "assignment",
              "reference": {"start": query, "end": query + "computed".len()},
              "definition": {"start": bound, "end": bound + "computed".len()},
              "scope": {"start": source.find("def f").unwrap(), "end": source.len()}
            }
        })
    );
    assert!(!marker.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

#[test]
fn definition_stdin_refuses_untrusted_offsets_languages_encodings_and_inputs_without_frames() {
    let dir = Tmp::new();
    fs::write(dir.0.join("looks_like_input.py"), b"def f(x): return x").unwrap();
    for args in [
        &["definition-stdin", "python", "looks_like_input.py"][..],
        &["definition-stdin", "python", "+3"],
        &["definition-stdin", "python", "4294967296"],
        &["definition-stdin", "python", "1048577"],
        &["definition-stdin", "python", "0x0"],
        &["definition-stdin", "python", "0", "looks_like_input.py"],
        &["definition-stdin", "rust", "looks_like_input.py"],
        &["definition-stdin", "rust", "0", "looks_like_input.py"],
        &["definition-stdin", "rust", "+3"],
        &["definition-stdin", "rust", "1048577"],
        &["definition-stdin", "javascript", "0"],
        &["definition-stdin", "cpp", "0"],
    ] {
        let o = cmd().current_dir(&dir.0).args(args).output().unwrap();
        assert!(!o.status.success(), "{args:?}");
        assert!(o.stdout.is_empty(), "{args:?}");
    }
    for (offset, raw) in [
        ("3", b"xx\n".as_slice()),
        ("2", "#é\n".as_bytes()),
        ("0", b"\xff\xfe"),
        ("0", b"\xef\xbb\xbfdef f(): pass"),
        ("0", b"def f():\r\n    pass"),
    ] {
        let o = with_snapshot(&["definition-stdin", "python", offset], raw, &dir.0);
        // EOF itself is a valid location, but it never denotes a reference.
        if raw == b"xx\n" {
            assert_eq!(json(o)["result"]["reason"], "not_a_reference");
        } else {
            assert!(!o.status.success() && o.stdout.is_empty(), "{raw:?}");
        }
    }
    let flood = vec![b' '; forma_lang::MAX_SOURCE_BYTES + 1];
    let over = with_snapshot(&["definition-stdin", "python", "0"], &flood, &dir.0);
    assert!(!over.status.success() && over.stdout.is_empty());
}

#[test]
fn definition_not_found_wire_never_retains_a_target_or_reuses_declaration_results() {
    let dir = Tmp::new();
    for (source, reason) in [
        ("def f(x):\n    x = 1\n    return x", "ambiguous_binding"),
        ("def f(x):\n    return x\ndef broken(:", "parse_error"),
        ("def f(x):\n    x.proc\n    return x", "unsupported_scope"),
    ] {
        let at = source.find("return x").unwrap() + "return ".len();
        let reply = json(with_snapshot(
            &["definition-stdin", "python", &at.to_string()],
            source.as_bytes(),
            &dir.0,
        ));
        assert_eq!(
            reply["result"],
            serde_json::json!({"status":"not_found", "reason":reason})
        );
        assert_eq!(reply["query_byte"], at);
        assert!(reply.get("symbols").is_none());
    }
}
