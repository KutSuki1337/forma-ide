use std::collections::BTreeSet;
use std::io;

use quick_xml::{
    events::{BytesStart, Event},
    Reader, XmlVersion,
};

use super::{entry, invalid, Preview, Project, MAX_PROJECTS};

const MAX_XML_EVENTS: usize = 8192;
const MAX_XML_DEPTH: usize = 64;
const MAX_ATTRIBUTES: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Frame {
    Root,
    Folder,
    Configurations,
    Project,
    Opaque,
}

#[derive(Default)]
struct Attributes {
    path: Option<String>,
    version: Option<String>,
    name: Option<String>,
    explicit_type: bool,
    namespace: bool,
}

fn attrs(e: &BytesStart<'_>, reader: &Reader<&[u8]>) -> io::Result<Attributes> {
    let mut fields = Attributes::default();
    for (n, item) in e.attributes().enumerate() {
        if n == MAX_ATTRIBUTES {
            return Err(invalid("solution XML attribute limit exceeded"));
        }
        let attr = item.map_err(|_| invalid("invalid or duplicate solution XML attribute"))?;
        let key = attr.key.as_ref();
        // Validate even ignored attribute values using only XML's built-in entities.
        let value = attr
            .decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
            .map_err(|_| invalid("unsupported solution XML attribute encoding or entity"))?;
        match key {
            b"Path" => fields.path = Some(value.into_owned()),
            b"Version" => fields.version = Some(value.into_owned()),
            b"Name" => fields.name = Some(value.into_owned()),
            b"Type" => fields.explicit_type = true,
            _ if key == b"xmlns" || key.starts_with(b"xmlns:") => fields.namespace = true,
            _ => (),
        }
    }
    Ok(fields)
}

#[derive(Default)]
struct State {
    preview: Preview,
    seen: BTreeSet<String>,
    types: BTreeSet<String>,
    platforms: BTreeSet<String>,
    started: bool,
    declaration: bool,
}

impl State {
    fn open(
        &mut self,
        e: &BytesStart<'_>,
        reader: &Reader<&[u8]>,
        parent: Option<Frame>,
    ) -> io::Result<Frame> {
        let f = attrs(e, reader)?;
        if f.namespace {
            return Err(invalid("solution XML namespaces are not supported"));
        }
        let name = e.name();
        let name = name.as_ref();
        let p = &mut self.preview;
        let frame = match (parent, name) {
            (None, b"Solution") if !self.started => {
                if f.version.as_deref().is_some_and(|s| {
                    s != "1"
                        && !s
                            .strip_prefix("1.")
                            .is_some_and(|m| !m.is_empty() && m.bytes().all(|n| n.is_ascii_digit()))
                }) {
                    return Err(invalid("unsupported solution XML version"));
                }
                self.started = true;
                Frame::Root
            }
            (None, _) => return Err(invalid("expected one Visual Studio Solution XML root")),
            (Some(Frame::Root | Frame::Folder), b"Folder") => {
                if p.projects.len() + p.malformed_projects == MAX_PROJECTS {
                    return Err(invalid("solution project count exceeds preview limit"));
                }
                p.projects.push(Project {
                    kind: "solution-folder",
                    path: None,
                    applicability: "virtual-folder-not-imported",
                });
                Frame::Folder
            }
            (Some(Frame::Root | Frame::Folder), b"Project") => {
                if p.projects.len() + p.malformed_projects == MAX_PROJECTS {
                    return Err(invalid("solution project count exceeds preview limit"));
                }
                if let Some(path) = f.path {
                    let mut row = entry(&path, "");
                    if f.explicit_type && row.path.is_some() {
                        row.kind = "unsupported";
                        row.path = None;
                        row.applicability = "explicit-project-type-unverified";
                    }
                    if let Some(path) = &row.path {
                        let key = path
                            .split('/')
                            .filter(|part| *part != ".")
                            .collect::<Vec<_>>()
                            .join("/")
                            .to_lowercase();
                        if !self.seen.insert(key) {
                            return Err(invalid("duplicate solution project path"));
                        }
                    }
                    p.projects.push(row);
                } else {
                    p.malformed_projects += 1;
                }
                Frame::Project
            }
            (Some(Frame::Root), b"Configurations") => Frame::Configurations,
            (Some(Frame::Configurations), b"BuildType" | b"Platform") => {
                let set = if name == b"BuildType" {
                    &mut self.types
                } else {
                    &mut self.platforms
                };
                if let Some(name) = f.name.filter(|s| {
                    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
                }) {
                    set.insert(name.to_lowercase());
                } else {
                    p.unimported_sections += 1;
                }
                Frame::Opaque
            }
            (Some(Frame::Opaque), _) => Frame::Opaque,
            (Some(_), _) => {
                p.unimported_sections += 1;
                Frame::Opaque
            }
        };
        Ok(frame)
    }
}

pub(super) fn parse(data: &[u8]) -> io::Result<Preview> {
    let raw = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let text =
        std::str::from_utf8(raw).map_err(|_| invalid("solution XML preview requires UTF-8"))?;
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_comments = true;
    let mut state = State::default();
    let mut stack = Vec::new();
    for _ in 0..MAX_XML_EVENTS {
        let event = reader
            .read_event()
            .map_err(|_| invalid("malformed solution XML"))?;
        match event {
            Event::Start(e) => {
                if stack.len() == MAX_XML_DEPTH {
                    return Err(invalid("solution XML nesting limit exceeded"));
                }
                stack.push(state.open(&e, &reader, stack.last().copied())?);
            }
            Event::Empty(e) => {
                if stack.len() == MAX_XML_DEPTH {
                    return Err(invalid("solution XML nesting limit exceeded"));
                }
                state.open(&e, &reader, stack.last().copied())?;
            }
            Event::End(_) => {
                if stack.pop().is_none() {
                    return Err(invalid("unexpected end of solution XML element"));
                }
            }
            Event::Decl(d) if !state.started && !state.declaration => {
                if d.version().ok().as_deref() != Some(b"1.0")
                    || d.encoding()
                        .is_some_and(|v| !v.is_ok_and(|s| s.eq_ignore_ascii_case(b"UTF-8")))
                {
                    return Err(invalid("unsupported solution XML declaration"));
                }
                state.declaration = true;
            }
            Event::Text(t) if t.iter().all(u8::is_ascii_whitespace) => (),
            Event::Text(_) | Event::CData(_) if stack.last() == Some(&Frame::Opaque) => (),
            Event::Comment(_) => (),
            Event::Eof if stack.is_empty() && state.started => {
                state.preview.xml_build_types = Some(state.types.len());
                state.preview.xml_platforms = Some(state.platforms.len());
                state.preview.solution_configurations = state.types.len() * state.platforms.len();
                return Ok(state.preview);
            }
            _ => return Err(invalid("unsupported or incomplete solution XML structure")),
        }
    }
    Err(invalid("solution XML event limit exceeded"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn previews_only_supported_project_metadata() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <Solution Version="1.0" Description="never-emitted">
          <Configurations><BuildType Name="Debug"/><BuildType Name="Release"/><Platform Name="x64"/></Configurations>
          <Folder Name="/不要/"><Project Path="src\工具&amp;App.csproj"/><File Path="../never-emitted.txt"/></Folder>
          <Project Path="private.csproj" Type="custom-project-type"/>
          <Project Path="file://bad.csproj"/>
          <Properties Name="ignored"><Property Name="value" Value="never-emitted"/></Properties>
        </Solution>"#;
        let p = parse(xml.as_bytes()).unwrap();
        assert_eq!(p.projects.len(), 4);
        assert_eq!(p.projects[1].path.as_deref(), Some("src/工具&App.csproj"));
        assert_eq!(
            p.projects[2].applicability,
            "explicit-project-type-unverified"
        );
        assert!(p.projects[3].path.is_none());
        assert_eq!(p.xml_build_types, Some(2));
        assert_eq!(p.xml_platforms, Some(1));
        assert_eq!(p.solution_configurations, 2);
        assert_eq!(p.unimported_sections, 2);
        let report = serde_json::to_string(&p).unwrap();
        for v in [
            "never-emitted",
            "private.csproj",
            "custom-project-type",
            "不要",
            "file:",
        ] {
            assert!(!report.contains(v));
        }
    }

    #[test]
    fn refuses_unsupported_versions_and_external_or_ambiguous_documents() {
        for xml in [
            "<!DOCTYPE Solution SYSTEM 'local'><Solution/>",
            "<?outside target?><Solution/>",
            "<Solution><Project Path='&unsupported;'/></Solution>",
            "<Solution Version='2.0'/>",
            "<Solution xmlns='urn:unknown'/>",
            "<Solution/><Solution/>",
            "<Solution><Project Path='x.csproj'/><Project Path='./X.CSPROJ'/></Solution>",
            "<Solution><Folder></Solution>",
        ] {
            assert!(parse(xml.as_bytes()).is_err(), "{xml}");
        }
        assert!(parse(b"<Solution/>").is_ok());
    }
}
