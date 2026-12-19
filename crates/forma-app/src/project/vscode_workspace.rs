//! Aggregate-only preview of an explicitly selected local VS Code workspace.
//! The JSONC subset is UTF-8 JSON with optional BOM, comments and trailing
//! commas. It resolves no workspace paths, applies no settings and invokes
//! no workspace tools. Counts describe declarations, not existing folders.

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use cap_fs_ext::{DirExt, MetadataExt as Identity};
use cap_std::fs::{Dir, File, Metadata};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserializer, Serialize};
use serde_json::{Map, Number, Value};

use super::{invalid, preview_open_options, read_bounded_preview, MAX_IMPORT};

const MAX_PATH_BYTES: usize = 4096;
const MAX_COMPONENTS: usize = 64;
const MAX_JSON_DEPTH: usize = 24;
const MAX_JSON_VALUES: usize = 4096;
const MAX_FOLDERS: usize = 256;
const MAX_PREFERENCES: usize = 256;
const MAX_FOLDER_BYTES: usize = 1024;
const MAX_FOLDER_DEPTH: usize = 32;

#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Preview {
    portable_relative_folders: usize,
    unsupported_folder_shapes: usize,
    unsupported_folder_paths: usize,
    compatible_preferences: usize,
    incompatible_preferences: usize,
    unrecognized_preferences: usize,
    ignored_top_level_sections: usize,
    files_changed: usize,
}

pub fn preview(path: &Path) -> io::Result<Preview> {
    let file = open_selected(path)?;
    let before = stamp(&file)?;
    let bytes = read_bounded_preview(&file)
        .map_err(|_| invalid("cannot read the bounded selected VS Code workspace"))?;
    if bytes.len() as u64 != before.size || stamp(&file)? != before {
        return Err(invalid("selected VS Code workspace changed during preview"));
    }
    // Reopen only the same selected name through freshly checked capabilities.
    // No contents are read on this second handle.
    if stamp(&open_selected(path)?)? != before {
        return Err(invalid("selected VS Code workspace changed during preview"));
    }
    parse(&bytes)
}

fn open_selected(path: &Path) -> io::Result<File> {
    let unavailable = || invalid("cannot verify the selected local VS Code workspace");
    if !path.is_absolute()
        || path.as_os_str().as_encoded_bytes().len() > MAX_PATH_BYTES
        || path.components().count() > MAX_COMPONENTS
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("code-workspace"))
        || path.components().any(navigation)
    {
        return Err(invalid("select one absolute local .code-workspace file"));
    }
    // The existing local-disk policy checks mount prefixes (and Windows drive
    // kind) before touching data, and does not resolve any symbolic link.
    let verified = forma_tools::toolchains::direct_local_path(path).map_err(|_| unavailable())?;
    let mut anchor = PathBuf::new();
    let mut names = Vec::new();
    for component in verified.components() {
        match component {
            Component::Prefix(_) | Component::RootDir if names.is_empty() => {
                anchor.push(component.as_os_str());
            }
            Component::Normal(name) if name != "." && name != ".." => names.push(name),
            _ => return Err(unavailable()),
        }
    }
    let Some((leaf, parents)) = names.split_last() else {
        return Err(unavailable());
    };
    if !anchor.is_absolute() {
        return Err(unavailable());
    }
    let mut dir =
        Dir::open_ambient_dir(anchor, cap_std::ambient_authority()).map_err(|_| unavailable())?;
    for name in parents {
        dir = dir.open_dir_nofollow(*name).map_err(|_| unavailable())?;
        if reparse(&dir.dir_metadata().map_err(|_| unavailable())?) {
            return Err(unavailable());
        }
    }
    let meta = dir.symlink_metadata(*leaf).map_err(|_| unavailable())?;
    if !meta.file_type().is_file() || reparse(&meta) {
        return Err(unavailable());
    }
    if meta.len() > MAX_IMPORT {
        return Err(invalid("VS Code workspace preview exceeds 512 KiB"));
    }
    dir.open_with(*leaf, &preview_open_options())
        .map_err(|_| unavailable())
}

fn navigation(component: Component<'_>) -> bool {
    matches!(component, Component::CurDir | Component::ParentDir)
        || matches!(component, Component::Normal(name) if name == "." || name == "..")
}

#[derive(Eq, PartialEq)]
struct Stamp {
    size: u64,
    modified: SystemTime,
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

fn stamp(file: &File) -> io::Result<Stamp> {
    let unavailable = || invalid("cannot verify the selected local VS Code workspace");
    let meta = file.metadata().map_err(|_| unavailable())?;
    // Use by-handle identity and link count; never consume a hard-linked
    // document that could alias another file outside the selected location.
    if !meta.file_type().is_file() || reparse(&meta) || Identity::nlink(&meta) != 1 {
        return Err(unavailable());
    }
    if meta.len() > MAX_IMPORT {
        return Err(invalid("VS Code workspace preview exceeds 512 KiB"));
    }
    #[cfg(unix)]
    use cap_std::fs::MetadataExt as _;
    Ok(Stamp {
        size: meta.len(),
        modified: meta.modified().map_err(|_| unavailable())?.into_std(),
        identity: (Identity::dev(&meta), Identity::ino(&meta)),
        #[cfg(unix)]
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

#[cfg(windows)]
fn reparse(meta: &Metadata) -> bool {
    use cap_std::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(_: &Metadata) -> bool {
    false
}

fn parse(raw: &[u8]) -> io::Result<Preview> {
    if raw.len() as u64 > MAX_IMPORT {
        return Err(invalid("VS Code workspace preview exceeds 512 KiB"));
    }
    let json = normalize_jsonc(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw))?;
    let malformed = || invalid("invalid, ambiguous or over-limit VS Code workspace JSONC");
    let mut parser = serde_json::Deserializer::from_slice(&json);
    let mut remaining = MAX_JSON_VALUES;
    let value = Node {
        depth: 0,
        remaining: &mut remaining,
    }
    .deserialize(&mut parser)
    .map_err(|_| malformed())?;
    parser.end().map_err(|_| malformed())?;
    project(&value)
}

fn project(value: &Value) -> io::Result<Preview> {
    let root = value
        .as_object()
        .ok_or_else(|| invalid("expected a VS Code workspace object"))?;
    let folders = root
        .get("folders")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("VS Code workspace requires a folders array"))?;
    let settings = root
        .get("settings")
        .map(|value| {
            value
                .as_object()
                .ok_or_else(|| invalid("VS Code workspace settings must be an object"))
        })
        .transpose()?;
    if folders.len() > MAX_FOLDERS || settings.is_some_and(|s| s.len() > MAX_PREFERENCES) {
        return Err(invalid(
            "VS Code workspace exceeds folder or preference limit",
        ));
    }
    let mut preview = Preview {
        ignored_top_level_sections: root
            .keys()
            .filter(|key| !matches!(key.as_str(), "folders" | "settings"))
            .count(),
        ..Preview::default()
    };
    for entry in folders {
        match entry.as_object() {
            Some(folder)
                if folder
                    .keys()
                    .all(|key| matches!(key.as_str(), "path" | "name"))
                    && folder.get("name").is_none_or(Value::is_string) =>
            {
                match folder.get("path").and_then(Value::as_str) {
                    Some(path) if portable(path) => preview.portable_relative_folders += 1,
                    Some(_) => preview.unsupported_folder_paths += 1,
                    None => preview.unsupported_folder_shapes += 1,
                }
            }
            _ => preview.unsupported_folder_shapes += 1,
        }
    }
    if let Some(settings) = settings {
        for (key, value) in settings {
            let compatible = match key.as_str() {
                "files.encoding" => matches!(value.as_str(), Some("utf8" | "utf8bom")),
                "files.eol" => matches!(value.as_str(), Some("\n" | "\r\n")),
                _ => {
                    preview.unrecognized_preferences += 1;
                    continue;
                }
            };
            if compatible {
                preview.compatible_preferences += 1;
            } else {
                preview.incompatible_preferences += 1;
            }
        }
    }
    Ok(preview)
}

fn portable(path: &str) -> bool {
    if path == "." {
        return true;
    }
    path.len() <= MAX_FOLDER_BYTES
        && path.split('/').enumerate().all(|(depth, name)| {
            if depth >= MAX_FOLDER_DEPTH
                || name.is_empty()
                || name.len() > 120
                || name.starts_with(' ')
                || name.ends_with(['.', ' '])
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b' '))
            {
                return false;
            }
            let stem = name
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end_matches(' ')
                .to_ascii_uppercase();
            !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                && !((stem.starts_with("COM") || stem.starts_with("LPT"))
                    && matches!(stem.as_bytes().get(3..), Some([b'1'..=b'9'])))
        })
}

struct Node<'a> {
    depth: usize,
    remaining: &'a mut usize,
}

impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH || *self.remaining == 0 {
            return Err(de::Error::custom("workspace JSONC shape limit"));
        }
        *self.remaining -= 1;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Node<'_> {
    type Value = Value;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("bounded workspace JSONC metadata")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| E::custom("unsupported workspace JSONC number"))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Value, E> {
        Ok(Value::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut rows = Vec::new();
        while let Some(value) = seq.next_element_seed(Node {
            depth: self.depth + 1,
            remaining: &mut *self.remaining,
        })? {
            rows.push(value);
        }
        Ok(Value::Array(rows))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(name) = map.next_key::<String>()? {
            if fields.contains_key(&name) {
                return Err(de::Error::custom("duplicate workspace JSONC key"));
            }
            let value = map.next_value_seed(Node {
                depth: self.depth + 1,
                remaining: &mut *self.remaining,
            })?;
            fields.insert(name, value);
        }
        Ok(Value::Object(fields))
    }
}

/// For preview, skip comments/trailing commas without modifying the input
/// file or shifting parser positions. Respect escaped strings throughout.
fn normalize_jsonc(raw: &[u8]) -> io::Result<Vec<u8>> {
    std::str::from_utf8(raw).map_err(|_| invalid("VS Code workspace must be UTF-8"))?;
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
    Ok(uncomments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_bounded_jsonc_without_interpreting_quoted_content() {
        let bytes = normalize_jsonc(
            br#"{
                // only the comment is discarded
                "items": ["https://example.invalid/a/* literal */",],
                /* keep the string */ "quoted": "escaped \" // literal",
            }"#,
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["items"][0], "https://example.invalid/a/* literal */");
        assert_eq!(value["quoted"], "escaped \" // literal");
        let bom = parse(b"\xef\xbb\xbf{\"folders\":[],}").unwrap();
        assert_eq!(bom, Preview::default());
        for malformed in [b"{/*".as_slice(), b"[, ]", b"{,}", b"[1,,]", b"{\"key\":,}"] {
            assert!(parse(malformed).is_err());
        }
    }

    #[test]
    fn projects_only_portable_relative_entries_and_representable_preferences() {
        let source = br#"{
            "folders": [
                {"path": ".", "name": "unreported folder title"},
                {"path": "mobile/fixture-src"},
                {"path": "../unselected-fixture"},
                {"path": "${workspaceFolder}/other"},
                {"uri": "https://example.invalid/unopened-fixture"},
                {"path": "relative", "uri": "unreported second source"}
            ],
            "settings": {
                "files.encoding": "utf8bom",
                "files.eol": "\r\n",
                "fixture.private-setting-name": "unreported setting value"
            },
            "tasks": {"label": "unreported task"},
            "launch": {"program": "unreported launched path"}
        }"#;
        let got = parse(source).unwrap();
        assert_eq!(
            got,
            Preview {
                portable_relative_folders: 2,
                unsupported_folder_shapes: 2,
                unsupported_folder_paths: 2,
                compatible_preferences: 2,
                unrecognized_preferences: 1,
                ignored_top_level_sections: 2,
                ..Preview::default()
            }
        );
        let out = serde_json::to_string(&got).unwrap();
        for marker in [
            "unreported",
            "fixture",
            "https:",
            "utf8bom",
            "workspaceFolder",
            "private-setting-name",
        ] {
            assert!(!out.contains(marker));
        }
        let unsupported =
            parse(br#"{"folders":[],"settings":{"files.encoding":true,"files.eol":"auto"}}"#)
                .unwrap();
        assert_eq!(unsupported.incompatible_preferences, 2);
    }

    #[test]
    fn rejects_ambiguous_shape_and_bounds_without_disclosing_fields() {
        for invalid in [
            br#"{"folders":[],"folders":[{"path":"fixture"}]}"#.as_slice(),
            br#"{"folders":[{"path":"one","p\u0061th":"two"}]}"#,
            br#"{"folders":[],"settings":{"files.encoding":"utf8","files.encoding":"utf8bom"}}"#,
            br#"{"folders":[],"tasks":{"fixture-key-only-for-test":"one","fixture-key-only-for-test":"two"}}"#,
            br#"{"folders":[],"settings":[]}"#,
            br#"{"configurations":[]}"#,
        ] {
            let failure = parse(invalid).unwrap_err().to_string();
            assert!(!failure.contains("fixture-key-only-for-test"));
        }
        assert!(parse(&vec![b' '; MAX_IMPORT as usize + 1]).is_err());
        let deep = format!(
            r#"{{"folders":[],"other":{}null{}}}"#,
            "[".repeat(MAX_JSON_DEPTH + 1),
            "]".repeat(MAX_JSON_DEPTH + 1)
        );
        assert!(parse(deep.as_bytes()).is_err());
        let many = format!(
            r#"{{"folders":[],"other":[{}]}}"#,
            vec!["null"; MAX_JSON_VALUES].join(",")
        );
        assert!(parse(many.as_bytes()).is_err());
        let folders = format!(
            r#"{{"folders":[{}]}}"#,
            vec![r#"{"path":"one"}"#; MAX_FOLDERS + 1].join(",")
        );
        assert!(parse(folders.as_bytes()).is_err());
    }

    #[test]
    fn folder_paths_are_portable_lexically_only() {
        for accepted in [".", "fixture", "one/two-three", "one/my folder"] {
            assert!(portable(accepted));
        }
        for refused in [
            "",
            "one/../two",
            "one/.",
            "one//two",
            "/unselected",
            r"C:\unselected",
            "one/CON.txt",
            "one/CON .txt",
            "one/LPT3",
            "one/trailing.",
            "one/space ",
            "one/%OTHER%",
            "one/${workspaceFolder}",
            "one/проект",
        ] {
            assert!(!portable(refused));
        }
    }
}
