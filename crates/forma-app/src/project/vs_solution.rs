mod slnx;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use serde::Serialize;
use std::io::{self, Read};
use std::path::Path;

use super::{invalid, MAX_IMPORT};

const MAGIC: &str = "Microsoft Visual Studio Solution File, Format Version ";
const FOLDER: &str = "2150E333-8FDC-42A3-9474-1A3956D46DE8";
const LEGACY_FOLDER: &str = "66A26720-8FB5-11D2-AA7E-00C04F688DDE";
const MAX_PROJECTS: usize = 1024;

#[derive(Debug, Serialize)]
pub struct Project {
    kind: &'static str,
    path: Option<String>,
    applicability: &'static str,
}

#[derive(Debug, Default, Serialize)]
pub struct Preview {
    projects: Vec<Project>,
    malformed_projects: usize,
    solution_configurations: usize,
    unimported_sections: usize,
    files_changed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    xml_build_types: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    xml_platforms: Option<usize>,
}

fn entry(path: &str, typ: &str) -> Project {
    let path = path.replace('\\', "/");
    let file = Path::new(&path);
    let kind = if typ.eq_ignore_ascii_case(FOLDER) || typ.eq_ignore_ascii_case(LEGACY_FOLDER) {
        "solution-folder"
    } else {
        match file
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("csproj") => "csharp",
            Some("vbproj") => "visual-basic",
            Some("fsproj") => "fsharp",
            Some("vcxproj") => "cpp",
            Some("wapproj") => "packaging",
            Some("sqlproj") => "sql",
            _ => "unsupported",
        }
    };
    let valid_path = path.len() <= 4096
        && !path.contains([':', '%', '$', '*', '?', '<', '>', '|'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|segment| {
            segment == "."
                || (!segment.is_empty() && segment != ".." && !segment.ends_with(['.', ' ']))
        })
        && !file.is_absolute();
    match (kind, valid_path) {
        ("solution-folder", _) => Project {
            kind,
            path: None,
            applicability: "virtual-folder-not-imported",
        },
        (_, false) => Project {
            kind,
            path: None,
            applicability: "external-or-unverified",
        },
        ("unsupported", true) => Project {
            kind,
            path: None,
            applicability: "unsupported-project-type",
        },
        (_, true) => Project {
            kind,
            path: Some(path),
            applicability: "local-relative-preview-only",
        },
    }
}

fn quoted(s: &str) -> Option<(&str, &str)> {
    s.trim_start().strip_prefix('"')?.split_once('"')
}

fn guid(s: &str) -> Option<&str> {
    let code = s.strip_prefix('{')?.strip_suffix('}')?;
    if code.len() != 36
        || !code.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    Some(code)
}

fn parse_project(line: &str) -> Option<Project> {
    let (typ, tail) = quoted(line.strip_prefix("Project(")?)?;
    let (_, tail) = quoted(
        tail.trim_start()
            .strip_prefix(')')?
            .trim_start()
            .strip_prefix('=')?,
    )?;
    let (path, tail) = quoted(tail.trim_start().strip_prefix(',')?)?;
    let (project_id, tail) = quoted(tail.trim_start().strip_prefix(',')?)?;
    guid(project_id)?;
    tail.trim().is_empty().then_some(entry(path, guid(typ)?))
}

fn decode(data: &[u8]) -> io::Result<String> {
    if let Some((raw, little)) = data
        .strip_prefix(&[0xff, 0xfe])
        .map(|b| (b, true))
        .or_else(|| data.strip_prefix(&[0xfe, 0xff]).map(|b| (b, false)))
    {
        if !raw.len().is_multiple_of(2) {
            return Err(invalid("invalid UTF-16 solution"));
        }
        let words: Vec<_> = raw
            .chunks_exact(2)
            .map(|p| {
                if little {
                    u16::from_le_bytes([p[0], p[1]])
                } else {
                    u16::from_be_bytes([p[0], p[1]])
                }
            })
            .collect();
        return String::from_utf16(&words).map_err(|_| invalid("invalid UTF-16 solution"));
    }
    let raw = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| invalid("invalid UTF-8 solution"))
}

fn parse(data: &[u8]) -> io::Result<Preview> {
    let decoded = decode(data)?;
    let mut lines = decoded
        .lines()
        .map(str::trim)
        .skip_while(|line| line.is_empty());
    let supported = lines
        .next()
        .and_then(|s| s.strip_prefix(MAGIC))
        .is_some_and(|version| {
            let Some((major, minor)) = version.split_once('.') else {
                return false;
            };
            matches!(major, "10" | "11" | "12")
                && !minor.is_empty()
                && minor.len() <= 2
                && minor.bytes().all(|b| b.is_ascii_digit())
        });
    if !supported {
        return Err(invalid(
            "expected a supported classic Visual Studio solution",
        ));
    }
    let mut p = Preview::default();
    let mut in_project = false;
    let mut in_global = false;
    let mut in_config = false;
    for line in lines {
        match line {
            "EndProject" => in_project = false,
            "Global" if !in_project => in_global = true,
            "EndGlobal" if !in_project => {
                in_global = false;
                in_config = false;
            }
            "EndGlobalSection" if in_global => in_config = false,
            _ if !in_project && !in_global && line.starts_with("Project(") => {
                if p.projects.len() + p.malformed_projects == MAX_PROJECTS {
                    return Err(invalid("solution project count exceeds preview limit"));
                }
                if let Some(project) = parse_project(line) {
                    p.projects.push(project);
                } else {
                    p.malformed_projects += 1;
                }
                in_project = true;
            }
            _ if in_project && line.starts_with("ProjectSection(") => {
                p.unimported_sections += 1;
            }
            _ if in_global && line.starts_with("GlobalSection(") => {
                in_config = line.starts_with("GlobalSection(SolutionConfigurationPlatforms)");
                if !in_config {
                    p.unimported_sections += 1;
                }
            }
            _ if in_config => {
                if line.split_once('=').is_some_and(|(key, value)| {
                    key.trim()
                        .split_once('|')
                        .is_some_and(|(config, platform)| {
                            !config.trim().is_empty() && !platform.trim().is_empty()
                        })
                        && !value.trim().is_empty()
                }) {
                    p.solution_configurations += 1;
                }
            }
            _ => (),
        }
    }
    if in_project || in_global {
        return Err(invalid("incomplete or unsupported solution blocks"));
    }
    Ok(p)
}

pub fn preview(path: &Path) -> io::Result<Preview> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = cap_std::fs::File::open_ambient_with(path, &options, cap_std::ambient_authority())?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular solution file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_IMPORT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_IMPORT {
        return Err(invalid("solution preview exceeds 512 KiB"));
    }
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("slnx"))
    {
        slnx::parse(&bytes)
    } else {
        parse(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(name: &str, path: &str, typ: &str) -> String {
        format!("Project(\"{{{typ}}}\") = \"{name}\", \"{path}\", \"{{00000000-0000-0000-0000-000000000001}}\"\r\nEndProject\r\n")
    }

    #[test]
    fn interprets_classic_utf16_and_never_opens_referenced_paths() {
        let typ = "11111111-2222-3333-4444-555555555555";
        let document = format!("\r\n{MAGIC}12.00\r\n{}{}{}{}{}Global\r\n GlobalSection(SolutionConfigurationPlatforms) = preSolution\r\n Debug|Any CPU = Debug|Any CPU\r\n EndGlobalSection\r\n GlobalSection(Extra) = postSolution\r\n Hidden = sentinel-details\r\n EndGlobalSection\r\nEndGlobal\r\n",
            record("a, 名", r"source\工具.csproj", typ),
            record("b", r"..\sensitive.csproj", typ),
            record("c", r"C:\private.csproj", typ),
            record("d", "Virtual", FOLDER),
            record("e", "ignore.unknown", typ),
        );
        let mut bytes = vec![0xfe, 0xff];
        bytes.extend(document.encode_utf16().flat_map(u16::to_be_bytes));
        let p = parse(&bytes).unwrap();
        assert_eq!(p.projects.len(), 5);
        assert_eq!(p.projects[0].path.as_deref(), Some("source/工具.csproj"));
        assert!(p.projects[1..].iter().all(|x| x.path.is_none()));
        assert_eq!(p.projects[3].kind, "solution-folder");
        assert_eq!(p.solution_configurations, 1);
        assert_eq!(p.unimported_sections, 1);
        assert_eq!(p.files_changed, 0);
        let out = serde_json::to_string(&p).unwrap();
        for secret in ["sensitive.csproj", "private.csproj", "sentinel-details"] {
            assert!(!out.contains(secret));
        }
    }

    #[test]
    fn unsupported_or_incomplete_blocks_fail_closed() {
        for data in [
            b"<Solution/>".as_slice(),
            b"Microsoft Visual Studio Solution File, Format Version 99.00",
            b"Microsoft Visual Studio Solution File, Format Version 12.00\nProject(broken)",
            b"Microsoft Visual Studio Solution File, Format Version 12.00\nGlobal",
        ] {
            assert!(parse(data).is_err());
        }
        let bytes = format!("{MAGIC}12.00\nProject(broken)\nEndProject\n");
        assert_eq!(parse(bytes.as_bytes()).unwrap().malformed_projects, 1);
    }
}
