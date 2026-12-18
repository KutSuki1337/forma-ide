pub mod jetbrains_run;
pub mod vs_solution;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use serde::Serialize;
use serde_json::Value;
use std::io::{self, Read, Write};
use std::path::{Component, Path};

const MAX_IMPORT: u64 = 512 * 1024;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

/// For preview, skip comments/trailing commas without modifying the input
/// file or shifting parser positions. Respect escaped strings throughout.
fn jsonc(raw: &[u8]) -> io::Result<Value> {
    let mut uncomments = raw.to_vec();
    let mut i = 0;
    let mut quoted = false;
    while i < raw.len() {
        let c = raw[i];
        if quoted {
            match c {
                b'\\' => i += 1,
                b'"' => quoted = false,
                _ => (),
            }
        } else if c == b'"' {
            quoted = true;
        } else if raw.get(i..i + 2) == Some(b"//") {
            while i < raw.len() && !matches!(raw[i], b'\r' | b'\n') {
                uncomments[i] = b' ';
                i += 1;
            }
            continue;
        } else if raw.get(i..i + 2) == Some(b"/*") {
            uncomments[i..i + 2].fill(b' ');
            i += 2;
            while i + 1 < raw.len() && raw.get(i..i + 2) != Some(b"*/") {
                if !matches!(raw[i], b'\r' | b'\n') {
                    uncomments[i] = b' ';
                }
                i += 1;
            }
            if i + 1 >= raw.len() {
                return Err(invalid("unterminated workspace comment"));
            }
            uncomments[i..i + 2].fill(b' ');
            i += 2;
            continue;
        }
        i += 1;
    }
    quoted = false;
    i = 0;
    while i < uncomments.len() {
        let c = uncomments[i];
        if quoted {
            match c {
                b'\\' => i += 1,
                b'"' => quoted = false,
                _ => (),
            }
        } else if c == b'"' {
            quoted = true;
        } else if c == b','
            && !matches!(
                uncomments[..i].iter().rfind(|b| !b.is_ascii_whitespace()),
                None | Some(b'[' | b'{' | b',' | b':')
            )
            && matches!(
                uncomments[i + 1..]
                    .iter()
                    .find(|b| !b.is_ascii_whitespace()),
                Some(b']' | b'}')
            )
        {
            uncomments[i] = b' ';
        }
        i += 1;
    }
    serde_json::from_slice(&uncomments).map_err(|_| invalid("invalid VS Code workspace JSONC"))
}

#[derive(Serialize)]
pub struct FolderPreview {
    path: Option<String>,
    applicability: &'static str,
}

fn folder(value: &Value) -> FolderPreview {
    let Some(path) = value.get("path").and_then(Value::as_str) else {
        return FolderPreview {
            path: None,
            applicability: "uri-or-unsupported",
        };
    };
    if path.len() > 4096 || path.contains("${") || path.chars().any(char::is_control) {
        return FolderPreview {
            path: None,
            applicability: "variable-or-unsupported",
        };
    }
    let p = Path::new(path);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
        || path.contains('\\')
        || path.contains(':')
        || path.is_empty()
    {
        return FolderPreview {
            path: None,
            applicability: "outside-or-unverified",
        };
    }
    FolderPreview {
        path: Some(path.to_owned()),
        applicability: "local-relative-preview-only",
    }
}

#[derive(Serialize)]
pub struct LaunchPreview {
    kind: &'static str,
    request: &'static str,
    arguments: usize,
    environment: usize,
}

fn launch(value: &Value) -> LaunchPreview {
    let kind = match value.get("type").and_then(Value::as_str) {
        Some("python" | "debugpy") => "python",
        Some("cppvsdbg" | "cppdbg" | "lldb") => "native",
        Some("node" | "pwa-node") => "javascript",
        _ => "unsupported",
    };
    let request = match value.get("request").and_then(Value::as_str) {
        Some("launch") => "launch-preview-only",
        Some("attach") => "attach-not-imported",
        _ => "unsupported",
    };
    LaunchPreview {
        kind,
        request,
        arguments: value
            .get("args")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        environment: value
            .get("env")
            .and_then(Value::as_object)
            .map_or(0, serde_json::Map::len),
    }
}

#[derive(Serialize)]
pub struct ImportPreview {
    folders: Vec<FolderPreview>,
    launch: Vec<LaunchPreview>,
    settings_count: usize,
    tasks_count: usize,
    files_changed: usize,
}

fn read_preview_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        // A selected path might have become a FIFO before the file was opened.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = cap_std::fs::File::open_ambient_with(path, &options, cap_std::ambient_authority())?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular project metadata file"));
    }
    let mut data = Vec::new();
    file.take(MAX_IMPORT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_IMPORT {
        return Err(invalid("project preview exceeds 512 KiB"));
    }
    Ok(data)
}

pub fn preview_vscode(path: &Path) -> io::Result<ImportPreview> {
    let data = read_preview_file(path)?;
    let root = jsonc(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data))?;
    if !root.is_object() {
        return Err(invalid("expected a workspace or launch object"));
    }
    let launch_root = root.get("launch").unwrap_or(&root);
    Ok(ImportPreview {
        folders: root
            .get("folders")
            .and_then(Value::as_array)
            .map(|folders| folders.iter().map(folder).collect())
            .unwrap_or_default(),
        launch: launch_root
            .get("configurations")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(launch).collect())
            .unwrap_or_default(),
        settings_count: root
            .get("settings")
            .and_then(Value::as_object)
            .map_or(0, serde_json::Map::len),
        tasks_count: root
            .get("tasks")
            .and_then(|t| t.get("tasks"))
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        files_changed: 0,
    })
}

pub fn create_rust_cli(path: &Path) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(|| invalid("choose a new package directory name"))?;
    if name.len() > 48
        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        || matches!(name, "test" | "std" | "core" | "alloc")
    {
        return Err(invalid("invalid Cargo package name"));
    }
    std::fs::create_dir(path)?;
    let source = path.join("src");
    let manifest = path.join("Cargo.toml");
    let entry = source.join("main.rs");
    let mut created = Vec::new();
    let result = (|| {
        std::fs::create_dir(&source)?;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&manifest)?;
        created.push(&manifest);
        writeln!(
            f,
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\""
        )?;
        f.sync_all()?;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&entry)?;
        created.push(&entry);
        f.write_all(
            br#"fn greeting(name: &str) -> String {
    format!("Hello, {name}!")
}

fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| "world".into());
    println!("{}", greeting(&name));
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets_the_selected_name() {
        assert_eq!(super::greeting("Forma"), "Hello, Forma!");
    }
}
"#,
        )?;
        f.sync_all()
    })();
    if result.is_err() {
        for file in created.into_iter().rev() {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(source);
        let _ = std::fs::remove_dir(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_comments_without_damaging_quoted_text() {
        let preview = jsonc(
            br#"{
           // Ignore this line.
           "items": ["https://example.invalid/a/* literal */",],
           /* mixed comments */ "other": "escaped \" // literal",
        }"#,
        )
        .unwrap();
        assert_eq!(
            preview["items"][0],
            "https://example.invalid/a/* literal */"
        );
        assert_eq!(preview["other"], "escaped \" // literal");
        assert!(jsonc(b"{/*").is_err());
        for invalid in [b"[, ]".as_slice(), b"{,}", b"[1,,]", b"{\"key\":,}"] {
            assert!(jsonc(invalid).is_err());
        }
    }
    #[test]
    fn outside_paths_and_variable_values_are_not_returned() {
        assert!(folder(&serde_json::json!({"path":"../private"}))
            .path
            .is_none());
        assert!(
            folder(&serde_json::json!({"path":"${workspaceFolder}/test"}))
                .path
                .is_none()
        );
        assert_eq!(
            folder(&serde_json::json!({"path":"one/two"}))
                .path
                .as_deref(),
            Some("one/two")
        );
        let launch = launch(
            &serde_json::json!({"type":"debugpy","request":"launch","args":["fixture"],"env":{"EXAMPLE_MODE":"synthetic-only"}}),
        );
        assert_eq!(launch.environment, 1);
        assert!(!serde_json::to_string(&launch)
            .unwrap()
            .contains("synthetic-only"));
    }
}
