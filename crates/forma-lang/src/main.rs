//! Standalone read-only language worker. Receives a path or a bounded UTF-8
//! snapshot on stdin; never runs a compiler, interpreter, import or macro.
#![forbid(unsafe_code)]
use forma_lang::{
    analyze, detect, folds::folds, highlight::highlight, python_local_definition,
    python_next_local_use, rust_local_definition, Language, LANGUAGES, MAX_SOURCE_BYTES,
};
use forma_text::{Document, PagedDocument};
use serde::Serialize;
use serde_json::json;
use std::{
    error::Error,
    ffi::{OsStr, OsString},
    io::{self, Read, Write},
    path::Path,
    process::ExitCode,
    sync::atomic::AtomicBool,
};

const COORDS: &str = "normalized-utf8-bytes;half-open;one-based-lines-and-scalar-columns";
const USAGE:&str="forma-lang languages | symbols FILE | diagnostics FILE | goto FILE NAME | highlight FILE | folds FILE | analyze-stdin rust|python | highlight-stdin rust|python|javascript|typescript|c|cpp | folds-stdin rust|python | definition-stdin python|rust OFFSET | next-local-use-stdin python OFFSET";
fn emit(value: &impl Serialize) -> Result<(), Box<dyn Error>> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
fn read_snapshot() -> Result<Vec<u8>, Box<dyn Error>> {
    let mut raw = Vec::new();
    io::stdin()
        .lock()
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_SOURCE_BYTES {
        return Err("source exceeds 1 MiB UTF-8".into());
    }
    Ok(raw)
}

fn snapshot_offset(raw: &OsStr) -> Option<u32> {
    raw.to_str()
        .filter(|s| !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|offset| *offset <= MAX_SOURCE_BYTES as u32)
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let [cmd] = args.as_slice() {
        if cmd == "languages" {
            return emit(&json!({"languages":LANGUAGES}));
        }
        if cmd == "--help" || cmd == "-h" {
            println!("{USAGE}");
            return Ok(());
        }
    }
    let cancel = AtomicBool::new(false);
    if let [cmd, language, offset] = args.as_slice() {
        if cmd == "definition-stdin" {
            let local_definition = if language == "python" {
                python_local_definition
            } else if language == "rust" {
                rust_local_definition
            } else {
                return Err("only Python and explicit Rust local bindings are supported".into());
            };
            let offset = snapshot_offset(offset)
                .ok_or("offset must be a decimal byte within the bounded snapshot")?;
            let raw = read_snapshot()?;
            return emit(&local_definition(
                std::str::from_utf8(&raw)?,
                offset,
                &cancel,
            )?);
        }
        if cmd == "next-local-use-stdin" {
            if language != "python" {
                return Err("next local use supports Python only".into());
            }
            let offset = snapshot_offset(offset)
                .ok_or("offset must be a decimal byte within the bounded snapshot")?;
            let raw = read_snapshot()?;
            return emit(&python_next_local_use(
                std::str::from_utf8(&raw)?,
                offset,
                &cancel,
            )?);
        }
    }
    if let [cmd, language] = args.as_slice() {
        if cmd == "analyze-stdin" || cmd == "highlight-stdin" || cmd == "folds-stdin" {
            let lang = language
                .to_str()
                .and_then(Language::from_worker_arg)
                .ok_or("unsupported language")?;
            if cmd != "highlight-stdin" && !lang.supports_structure() {
                return Err(forma_lang::Error::UnsupportedStructure.into());
            }
            let raw = read_snapshot()?;
            let text = std::str::from_utf8(&raw)?;
            if cmd == "highlight-stdin" {
                return emit(&highlight(lang, text, &cancel)?);
            }
            if cmd == "folds-stdin" {
                return emit(&folds(lang, text, &cancel)?);
            }
            let analysis = analyze(lang, text, &cancel)?;
            return emit(
                &json!({"coordinate_system":COORDS,"language":lang,"symbols":analysis.symbols,"diagnostics":analysis.diagnostics}),
            );
        }
    }
    let (cmd, file, name) = match args.as_slice() {
        [cmd, file]
            if cmd == "symbols" || cmd == "diagnostics" || cmd == "highlight" || cmd == "folds" =>
        {
            (cmd.as_os_str(), file, None)
        }
        [cmd, file, name] if cmd == "goto" => (
            cmd.as_os_str(),
            file,
            Some(name.to_str().ok_or("query must be UTF-8")?),
        ),
        _ => return Err(USAGE.into()),
    };
    if name.is_some_and(|s| s.is_empty() || s.len() > 4096) {
        return Err("invalid symbol query length".into());
    }
    let path = Path::new(file);
    if cmd != "highlight" && matches!(detect(path, ""), Some(Language::C | Language::Cpp)) {
        return Err(forma_lang::Error::UnsupportedStructure.into());
    }
    // Page first instead of eagerly opening arbitrary file sizes. A 1 MiB
    // normalized buffer may be twice as large on disk (UTF-16 or CRLF).
    let paged = PagedDocument::open(path)?;
    if paged.len_bytes() > (2 * MAX_SOURCE_BYTES + 3) as u64 {
        return Err("file exceeds the bounded analysis window".into());
    }
    let raw = paged.read_window(0, paged.len_bytes() as usize)?;
    let document = Document::from_bytes(&raw)?;
    if document.len_bytes() > MAX_SOURCE_BYTES as u64 {
        return Err("source exceeds 1 MiB UTF-8".into());
    }
    let source = document.text();
    let language = detect(path, &source).ok_or("no implemented analyzer for this file")?;
    if cmd == "highlight" {
        return emit(&highlight(language, &source, &cancel)?);
    }
    if cmd == "folds" {
        return emit(&folds(language, &source, &cancel)?);
    }
    let result = analyze(language, &source, &cancel)?;
    let mut value =
        json!({"language":language,"coordinate_system":COORDS,"diagnostics":result.diagnostics});
    if cmd == "symbols" {
        value["symbols"] = serde_json::to_value(&result.symbols)?;
    }
    if let Some(name) = name {
        value["lookup"] = if result.diagnostics.is_empty() {
            serde_json::to_value(result.lookup(name))?
        } else {
            json!({"status":"parse_error"})
        };
    }
    emit(&value)
}
fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("forma-lang: {e}");
            ExitCode::FAILURE
        }
    }
}
