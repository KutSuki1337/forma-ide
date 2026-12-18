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
    assert_eq!(entries.len(), 2);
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
