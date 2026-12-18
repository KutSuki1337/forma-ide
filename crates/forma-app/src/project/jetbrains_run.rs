//! Bounded, read-only JetBrains run configuration metadata preview.
//! No configuration, XML reference, path, command, argument, environment,
//! macro, plugin, or before-launch operation is ever loaded or activated.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use quick_xml::events::{BytesDecl, BytesStart, Event};
use quick_xml::Reader;
use serde::Serialize;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Component, Path};

const MAX_BYTES: u64 = 512 * 1024;
const MAX_EVENTS: usize = 8192;
const MAX_DEPTH: usize = 64;
const MAX_ATTRIBUTES: usize = 64;
const MAX_CONFIGURATIONS: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Location {
    SharedRun,
    IdeaRunConfigurations,
}

/// These are preview categories, not tasks that this parser imports or runs.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Kind {
    JavaApplication,
    Junit,
    Gradle,
    Maven,
    Python,
    Cargo,
}

const TYPES: [(Kind, &[u8]); 6] = [
    (Kind::JavaApplication, b"Application"),
    (Kind::Junit, b"JUnit"),
    (Kind::Gradle, b"GradleRunConfiguration"),
    (Kind::Maven, b"MavenRunConfiguration"),
    (Kind::Python, b"PythonConfigurationType"),
    (Kind::Cargo, b"CargoCommandRunConfiguration"),
];

#[derive(Debug, Eq, PartialEq, Serialize)]
struct TypeCount {
    kind: Kind,
    count: usize,
}

#[derive(Debug, Default, Eq, PartialEq, Serialize)]
struct Skipped {
    unsupported_type: usize,
    missing_type: usize,
    default_template: usize,
    invalid_default_attribute: usize,
    other_component_elements: usize,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct Preview {
    location: Location,
    configurations: usize,
    recognized: usize,
    types: [TypeCount; TYPES.len()],
    skipped: Skipped,
    ignored_before_launch_blocks: usize,
    ignored_before_launch_entries: usize,
}

struct Selection<'a> {
    location: Location,
    project: &'a Path,
    filename: &'a OsStr,
}

#[derive(Clone, Copy)]
enum Frame {
    Component,
    Configuration,
    BeforeLaunch,
    Inert,
}

#[derive(Clone, Copy, Default)]
enum DefaultMarker {
    #[default]
    Unmarked,
    Template,
    Invalid,
}

#[derive(Default)]
struct Attributes {
    correct_manager: bool,
    has_type: bool,
    known_type: Option<usize>,
    default: DefaultMarker,
}

pub fn preview(path: &Path) -> io::Result<Preview> {
    let selected = selection(path)?;
    // The caller explicitly selected the project path. Resolve only the
    // documented directory components and only the single selected leaf
    // inside that capability; never enumerate or follow a configured path.
    let closed = |_| invalid("cannot open the selected local JetBrains run configuration");
    let project =
        Dir::open_ambient_dir(selected.project, cap_std::ambient_authority()).map_err(closed)?;
    let folder = match selected.location {
        Location::SharedRun => project.open_dir_nofollow(".run"),
        Location::IdeaRunConfigurations => project
            .open_dir_nofollow(".idea")
            .and_then(|idea| idea.open_dir_nofollow("runConfigurations")),
    }
    .map_err(closed)?;
    let meta = folder.symlink_metadata(selected.filename).map_err(closed)?;
    if !meta.file_type().is_file() {
        return Err(invalid(
            "select one direct regular JetBrains run XML file, not a link or directory",
        ));
    }
    if meta.len() > MAX_BYTES {
        return Err(invalid("JetBrains XML preview exceeds 512 KiB"));
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsExt;
        // If a non-cooperating process replaces the regular file with a FIFO
        // between metadata and open, do not block waiting for a writer.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = folder
        .open_with(selected.filename, &options)
        .map_err(closed)?;
    let meta = file.metadata().map_err(closed)?;
    if !meta.file_type().is_file() || meta.len() > MAX_BYTES {
        return Err(invalid(
            "selected JetBrains XML is no longer a bounded regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(closed)?;
    parse(&bytes, selected.location)
}

fn selection(path: &Path) -> io::Result<Selection<'_>> {
    let invalid_path =
        || invalid("select a .run/*.run.xml or .idea/runConfigurations/*.xml file explicitly");
    let encoded = path.as_os_str().as_encoded_bytes();
    if encoded.len() > 8192
        || encoded.contains(&0)
        || path
            .components()
            .any(|issue| matches!(issue, Component::ParentDir))
    {
        return Err(invalid_path());
    }
    #[cfg(unix)]
    if encoded.starts_with(b"//") {
        return Err(invalid_path());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        for part in path.components() {
            match part {
                Component::Prefix(prefix)
                    if !path.is_absolute()
                        || !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) =>
                {
                    return Err(invalid_path())
                }
                Component::Normal(name) if blocked_windows_name(name) => return Err(invalid_path()),
                _ => {}
            }
        }
    }
    let file = path.file_name().ok_or_else(invalid_path)?;
    let folder = path.parent().ok_or_else(invalid_path)?;
    let suffix = |extension: &[u8]| {
        let bytes = file.as_encoded_bytes();
        bytes.len() > extension.len() && bytes.ends_with(extension)
    };
    let (location, project) = match folder.file_name() {
        Some(name) if name == ".run" && suffix(b".run.xml") => (
            Location::SharedRun,
            folder.parent().ok_or_else(invalid_path)?,
        ),
        Some(name) if name == "runConfigurations" && suffix(b".xml") => {
            let idea = folder.parent().ok_or_else(invalid_path)?;
            if idea.file_name().is_none_or(|name| name != ".idea") {
                return Err(invalid_path());
            }
            (
                Location::IdeaRunConfigurations,
                idea.parent().ok_or_else(invalid_path)?,
            )
        }
        _ => return Err(invalid_path()),
    };
    let project = if project.as_os_str().is_empty() {
        Path::new(".")
    } else {
        project
    };
    Ok(Selection {
        location,
        project,
        filename: file,
    })
}

#[cfg(windows)]
fn blocked_windows_name(name: &OsStr) -> bool {
    let raw = name.as_encoded_bytes();
    if raw.contains(&b':') || raw.ends_with(b" ") || raw.ends_with(b".") {
        return true;
    }
    let stem = name
        .to_string_lossy()
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].into_iter().any(|prefix| {
        matches!(
            stem.strip_prefix(prefix),
            Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    })
}

fn parse(raw: &[u8], location: Location) -> io::Result<Preview> {
    if raw.len() as u64 > MAX_BYTES {
        return Err(invalid("JetBrains XML preview exceeds 512 KiB"));
    }
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    let text = std::str::from_utf8(raw).map_err(|_| invalid("JetBrains run XML must be UTF-8"))?;
    if !text.chars().all(|ch| xml_char(ch as u32)) {
        return Err(malformed());
    }
    let mut reader = Reader::from_reader(raw);
    let config = reader.config_mut();
    config.check_comments = true;
    config.check_end_names = true;
    config.allow_unmatched_ends = false;
    config.allow_dangling_amp = false;
    let mut frames = Vec::new();
    let mut seen_component = false;
    let mut events = 0;
    let mut preview = Preview {
        location,
        configurations: 0,
        recognized: 0,
        types: TYPES.map(|(kind, _)| TypeCount { kind, count: 0 }),
        skipped: Skipped::default(),
        ignored_before_launch_blocks: 0,
        ignored_before_launch_entries: 0,
    };
    loop {
        let offset = reader.buffer_position();
        let event = reader.read_event().map_err(|_| malformed())?;
        if matches!(event, Event::Eof) {
            break;
        }
        events += 1;
        if events > MAX_EVENTS {
            return Err(invalid("JetBrains XML preview exceeds the node limit"));
        }
        match event {
            Event::Start(ref tag) | Event::Empty(ref tag) => {
                if frames.len() >= MAX_DEPTH {
                    return Err(invalid("JetBrains XML preview exceeds the nesting limit"));
                }
                let closed = matches!(event, Event::Empty(_));
                let frame = visit(tag, &frames, &mut seen_component, &mut preview)?;
                if !closed {
                    frames.push(frame);
                }
            }
            Event::End(_) => {
                frames.pop().ok_or_else(malformed)?;
            }
            Event::Decl(declaration) if offset == 0 => validate_declaration(&declaration)?,
            Event::Decl(_) => return Err(malformed()),
            Event::Comment(_) => {}
            Event::Text(text) => {
                if (frames.len() <= 1 && !text.iter().copied().all(xml_space))
                    || text.windows(3).any(|window| window == b"]]>")
                {
                    return Err(malformed());
                }
            }
            Event::CData(_) if frames.len() > 1 => {}
            Event::CData(_) => return Err(malformed()),
            Event::GeneralRef(reference) => {
                if frames.len() <= 1 {
                    return Err(malformed());
                }
                validate_reference(&reference)?;
            }
            Event::DocType(_) => {
                return Err(invalid(
                    "DTD and entity declarations are not allowed in JetBrains preview",
                ))
            }
            Event::PI(_) => {
                return Err(invalid(
                    "XML processing instructions are not allowed in JetBrains preview",
                ))
            }
            Event::Eof => unreachable!(),
        }
    }
    if !seen_component || !frames.is_empty() {
        return Err(malformed());
    }
    Ok(preview)
}

fn visit(
    tag: &BytesStart<'_>,
    frames: &[Frame],
    seen_component: &mut bool,
    preview: &mut Preview,
) -> io::Result<Frame> {
    let qualified = tag.name();
    let name = qualified.as_ref();
    validate_name(name)?;
    let attrs = scan_attributes(
        tag,
        frames.is_empty(),
        matches!(frames, [Frame::Component]) && name == b"configuration",
    )?;
    Ok(match frames {
        [] => {
            if *seen_component || name != b"component" || !attrs.correct_manager {
                return Err(invalid(
                    "expected one JetBrains ProjectRunConfigurationManager component",
                ));
            }
            *seen_component = true;
            Frame::Component
        }
        [Frame::Component] if name == b"configuration" => {
            preview.configurations += 1;
            if preview.configurations > MAX_CONFIGURATIONS {
                return Err(invalid(
                    "JetBrains XML preview exceeds the configuration count limit",
                ));
            }
            match attrs.default {
                DefaultMarker::Template => preview.skipped.default_template += 1,
                DefaultMarker::Invalid => preview.skipped.invalid_default_attribute += 1,
                DefaultMarker::Unmarked if !attrs.has_type => preview.skipped.missing_type += 1,
                DefaultMarker::Unmarked => match attrs.known_type {
                    Some(index) => {
                        preview.types[index].count += 1;
                        preview.recognized += 1;
                    }
                    None => preview.skipped.unsupported_type += 1,
                },
            }
            Frame::Configuration
        }
        [Frame::Component] => {
            preview.skipped.other_component_elements += 1;
            Frame::Inert
        }
        [Frame::Component, Frame::Configuration] if name == b"method" => {
            preview.ignored_before_launch_blocks += 1;
            Frame::BeforeLaunch
        }
        [Frame::Component, Frame::Configuration, Frame::BeforeLaunch] => {
            preview.ignored_before_launch_entries += 1;
            Frame::Inert
        }
        _ => Frame::Inert,
    })
}

fn scan_attributes(
    tag: &BytesStart<'_>,
    root: bool,
    configuration: bool,
) -> io::Result<Attributes> {
    let mut output = Attributes::default();
    for (i, attr) in tag.attributes().with_checks(true).enumerate() {
        if i >= MAX_ATTRIBUTES {
            return Err(invalid("JetBrains XML preview exceeds the attribute limit"));
        }
        let attr = attr.map_err(|_| malformed())?;
        let key = attr.key.as_ref();
        let value = attr.value.as_ref();
        validate_name(key)?;
        if key == b"xmlns" {
            return Err(invalid(
                "XML namespaces are not supported in JetBrains preview",
            ));
        }
        if value.contains(&b'<') {
            return Err(malformed());
        }
        validate_attribute_refs(value)?;
        match key {
            b"name" if root => output.correct_manager = value == b"ProjectRunConfigurationManager",
            b"type" if configuration && !value.is_empty() => {
                output.has_type = true;
                output.known_type = TYPES.iter().position(|(_, id)| value == *id);
            }
            b"default" if configuration => {
                output.default = match value {
                    b"false" => DefaultMarker::Unmarked,
                    b"true" => DefaultMarker::Template,
                    _ => DefaultMarker::Invalid,
                }
            }
            _ => {}
        }
    }
    Ok(output)
}

fn validate_declaration(declaration: &BytesDecl<'_>) -> io::Result<()> {
    let raw = std::str::from_utf8(declaration).map_err(|_| malformed())?;
    if !raw.starts_with("xml") {
        return Err(malformed());
    }
    let prefix = BytesStart::from_content(raw, 3);
    let mut attrs = prefix.attributes();
    let first = attrs
        .next()
        .ok_or_else(malformed)?
        .map_err(|_| malformed())?;
    if first.key.as_ref() != b"version" || first.value.as_ref() != b"1.0" {
        return Err(invalid(
            "JetBrains preview accepts XML 1.0 encoded as UTF-8",
        ));
    }
    let (mut encoding, mut standalone) = (false, false);
    for attr in attrs {
        let attr = attr.map_err(|_| malformed())?;
        match attr.key.as_ref() {
            b"encoding" if !encoding && !standalone => {
                if !attr.value.eq_ignore_ascii_case(b"UTF-8") {
                    return Err(invalid("JetBrains run XML must be UTF-8"));
                }
                encoding = true;
            }
            b"standalone" if !standalone && matches!(attr.value.as_ref(), b"yes" | b"no") => {
                standalone = true
            }
            _ => return Err(malformed()),
        }
    }
    Ok(())
}

fn validate_attribute_refs(mut raw: &[u8]) -> io::Result<()> {
    while let Some(amp) = raw.iter().position(|byte| *byte == b'&') {
        let after = &raw[amp + 1..];
        let semi = after
            .iter()
            .take(17)
            .position(|byte| *byte == b';')
            .ok_or_else(entity_error)?;
        validate_reference(&after[..semi])?;
        raw = &after[semi + 1..];
    }
    Ok(())
}

fn validate_reference(raw: &[u8]) -> io::Result<()> {
    if matches!(raw, b"amp" | b"lt" | b"gt" | b"quot" | b"apos") {
        return Ok(());
    }
    let value = if let Some(hex) = raw.strip_prefix(b"#x") {
        numeric_reference(hex, 16, 8)
    } else if let Some(decimal) = raw.strip_prefix(b"#") {
        numeric_reference(decimal, 10, 10)
    } else {
        None
    };
    if value.is_some_and(xml_char) {
        Ok(())
    } else {
        Err(entity_error())
    }
}

fn numeric_reference(digits: &[u8], radix: u32, limit: usize) -> Option<u32> {
    if digits.is_empty() || digits.len() > limit {
        return None;
    }
    digits.iter().try_fold(0_u32, |value, byte| {
        value
            .checked_mul(radix)?
            .checked_add(char::from(*byte).to_digit(radix)?)
    })
}

fn validate_name(raw: &[u8]) -> io::Result<()> {
    let name = std::str::from_utf8(raw).map_err(|_| malformed())?;
    if name.contains(':') {
        return Err(invalid(
            "XML namespaces are not supported in JetBrains preview",
        ));
    }
    let mut chars = name.chars();
    if !chars.next().is_some_and(name_start) || !chars.all(|ch| name_start(ch)
        || matches!(ch, '-' | '.' | '0'..='9' | '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')) {
        return Err(malformed());
    }
    Ok(())
}

fn name_start(ch: char) -> bool {
    matches!(ch, '_' | 'A'..='Z' | 'a'..='z' | '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}'
        | '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}' | '\u{2070}'..='\u{218f}'
        | '\u{2c00}'..='\u{2fef}' | '\u{3001}'..='\u{d7ff}' | '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}' | '\u{10000}'..='\u{effff}')
}

fn xml_char(value: u32) -> bool {
    matches!(value, 0x9 | 0xa | 0xd | 0x20..=0xd7ff | 0xe000..=0xfffd | 0x10000..=0x10ffff)
}

fn xml_space(value: u8) -> bool {
    matches!(value, b' ' | b'\n' | b'\r' | b'\t')
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn malformed() -> io::Error {
    // Parser error display may include an attacker-controlled tag/attribute.
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed or unsupported JetBrains run XML",
    )
}

fn entity_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unusual or malformed XML entity is not allowed in JetBrains preview",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    const MARKER: &str = "fixture-value-do-not-disclose";
    const CLOSE: &str = "</component>";
    const OPEN: &str = r#"<component name="ProjectRunConfigurationManager">"#;
    const MINIMAL: &[u8] = br#"<component name="ProjectRunConfigurationManager"><configuration type="Application"/></component>"#;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let mut rng = [0; 8];
            getrandom::fill(&mut rng).unwrap();
            let stem = format!(
                "forma-jetbrains-test-{}-{:016x}",
                std::process::id(),
                u64::from_le_bytes(rng)
            );
            let dir = std::env::temp_dir().join(stem);
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn file(&self, path: &str, bytes: &[u8]) -> PathBuf {
            let target = self.0.join(path);
            fs::create_dir_all(target.parent().unwrap()).unwrap();
            fs::write(&target, bytes).unwrap();
            target
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn root(body: &str) -> Vec<u8> {
        format!("{OPEN}{body}{CLOSE}").into_bytes()
    }

    #[test]
    fn known_types_and_skipped_items_are_reported_without_source_values() {
        let xml = root(&format!(
            r#"
            <!-- {MARKER} -->
            <configuration name="{MARKER}" type="Application" default="false">
                <option name="PROGRAM_PARAMETERS" value="$PROJECT_DIR$ --{MARKER} &amp; &quot;quoted&quot;"/>
                <envs><env name="{MARKER}" value="{MARKER}"/></envs>
                <option name="WORKING_DIRECTORY" value="file://$USER_HOME$/{MARKER}"/>
                <method v="2"><option name="{MARKER}" enabled="true"/><option name="RunConfigurationTask" run_configuration_name="{MARKER}"><option/></option></method>
                <extension path="{MARKER}"/>
            </configuration>
            <configuration type="JUnit"/><configuration type="GradleRunConfiguration"/>
            <configuration type="MavenRunConfiguration"/><configuration type="PythonConfigurationType"/>
            <configuration type="CargoCommandRunConfiguration"><![CDATA[{MARKER}]]></configuration>
            <configuration type="{MARKER}"/><configuration name="{MARKER}"/>
            <configuration default="true" type="Application"/>
            <configuration default="{MARKER}" type="Application"/>
            <ref path="{MARKER}"><configuration type="Application"/></ref>
        "#
        ));
        let result = parse(&xml, Location::SharedRun).unwrap();
        assert_eq!(result.configurations, 10);
        assert_eq!(result.recognized, 6);
        assert!(result.types.iter().all(|count| count.count == 1));
        assert_eq!(
            result.skipped,
            Skipped {
                unsupported_type: 1,
                missing_type: 1,
                default_template: 1,
                invalid_default_attribute: 1,
                other_component_elements: 1
            }
        );
        assert_eq!(result.ignored_before_launch_blocks, 1);
        assert_eq!(result.ignored_before_launch_entries, 2);
        let display = serde_json::to_string(&result).unwrap();
        assert!(!display.contains(MARKER));
        assert!(!display.contains("PROJECT_DIR") && !display.contains("USER_HOME"));
        assert!(!display.contains("PROGRAM_PARAMETERS") && !display.contains("WORKING_DIRECTORY"));
        assert!(!format!("{result:?}").contains(MARKER));
    }

    #[test]
    fn reads_only_the_explicit_file_in_both_supported_locations() {
        let fixture = Fixture::new();
        let one = fixture.file(".run/проверка 例.run.xml", MINIMAL);
        let two = fixture.file(
            ".idea/runConfigurations/pytest.xml",
            &root(r#"<configuration type="PythonConfigurationType"/>"#),
        );
        let bad = fixture.file(
            ".run/sibling.run.xml",
            b"<!DOCTYPE component SYSTEM 'ignored'>",
        );
        let workspace = fixture.file(".idea/workspace.xml", MINIMAL);
        let mislocated = fixture.file("elsewhere/runConfigurations/a.xml", MINIMAL);
        let wrong_suffix = fixture.file(".run/not-run.xml", MINIMAL);
        let original = fs::metadata(&one).unwrap().modified().unwrap();
        assert_eq!(preview(&one).unwrap().location, Location::SharedRun);
        assert_eq!(
            preview(&two).unwrap().location,
            Location::IdeaRunConfigurations
        );
        assert_eq!(fs::read(&one).unwrap(), MINIMAL);
        assert_eq!(fs::metadata(&one).unwrap().modified().unwrap(), original);
        assert_eq!(
            fs::read(&bad).unwrap(),
            b"<!DOCTYPE component SYSTEM 'ignored'>"
        );
        for path in [workspace, mislocated, wrong_suffix] {
            assert!(preview(&path).is_err());
        }
        assert!(preview(&fixture.0.join(".run/../.run/проверка 例.run.xml")).is_err());
        assert_eq!(
            selection(Path::new(".run/a.run.xml")).unwrap().project,
            Path::new(".")
        );
        assert_eq!(
            selection(Path::new(".idea/runConfigurations/a.xml"))
                .unwrap()
                .project,
            Path::new(".")
        );
    }

    #[cfg(windows)]
    #[test]
    fn rejects_unc_stream_and_reserved_names_before_accessing_a_file() {
        for path in [
            r"\\example.invalid\share\.run\program.run.xml",
            r"C:\project\.idea\runConfigurations\NUL.xml",
            r"C:\project\.idea\runConfigurations\x.xml:ignored.xml",
        ] {
            assert!(selection(Path::new(path)).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symbolic_links_and_nonregular_objects_in_expected_locations() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let other = fixture.file("outside.xml", MINIMAL);
        let leaf = fixture.0.join(".run/linked.run.xml");
        fs::create_dir_all(leaf.parent().unwrap()).unwrap();
        symlink(other, &leaf).unwrap();
        assert!(preview(&leaf).is_err());
        let dir_leaf = fixture.0.join(".run/directory.run.xml");
        fs::create_dir(&dir_leaf).unwrap();
        assert!(preview(&dir_leaf).is_err());
        let bypass = fixture.file("alternate/fake.xml", MINIMAL);
        fs::create_dir(fixture.0.join(".idea")).unwrap();
        symlink(
            bypass.parent().unwrap(),
            fixture.0.join(".idea/runConfigurations"),
        )
        .unwrap();
        assert!(preview(&fixture.0.join(".idea/runConfigurations/fake.xml")).is_err());
    }

    #[test]
    fn refuses_dtd_entities_pi_and_malformed_lexical_content_without_echoing_it() {
        for xml in [
            format!(r#"<!DOCTYPE component SYSTEM "file:///synthetic/{MARKER}">{OPEN}{CLOSE}"#),
            format!(r#"<!DOCTYPE component [<!ENTITY x "{MARKER}">]>{OPEN}{CLOSE}"#),
            format!(r#"<?xml-stylesheet href="{MARKER}"?>{OPEN}{CLOSE}"#),
            format!(r#"{OPEN}<configuration name="&{MARKER};" type="Application"/>{CLOSE}"#),
            format!(
                r#"{OPEN}<configuration type="Application"><option>&{MARKER};</option></configuration>{CLOSE}"#
            ),
            format!(r#"{OPEN}<configuration name="&#x0; {MARKER}" type="Application"/>{CLOSE}"#),
            format!(r#"{OPEN}<configuration name="&#xD800; {MARKER}" type="Application"/>{CLOSE}"#),
            format!(r#"{OPEN}<configuration name="&amp {MARKER}" type="Application"/>{CLOSE}"#),
            format!(r#"{OPEN}<configuration name="abc<{MARKER}" type="Application"/>{CLOSE}"#),
            format!(r#"{OPEN}<configuration type="Application" type="{MARKER}"/>{CLOSE}"#),
            format!(r#"{OPEN}<configuration type="Application"></{MARKER}>{CLOSE}"#),
            format!(r#"{OPEN}<xi:include href="{MARKER}"/>{CLOSE}"#),
            format!(r#"{OPEN}<!-- {MARKER} -- invalid -->{CLOSE}"#),
            format!(r#"{OPEN}{CLOSE}{OPEN}{CLOSE}"#),
        ] {
            let error = parse(xml.as_bytes(), Location::SharedRun).unwrap_err();
            assert!(!error.to_string().contains(MARKER));
            assert!(!format!("{error:?}").contains(MARKER));
        }
    }

    #[test]
    fn accepts_utf8_bom_and_standard_xml_escapes_without_expanding_identifiers() {
        let mut bytes =
            b"\xef\xbb\xbf<?xml version='1.0' encoding='utf-8' standalone='yes'?>\n".to_vec();
        bytes.extend(root(
            r#"
          <configuration name="مهمة &#32; 例 &quot; &amp; &apos; &gt; &lt;" type="Application">
            <option>&#9; &#x1F680; &amp;</option>
          </configuration>
          <configuration type="App&#108;ication"/>
        "#,
        ));
        let ok = parse(&bytes, Location::SharedRun).unwrap();
        assert_eq!(ok.recognized, 1);
        assert_eq!(ok.skipped.unsupported_type, 1);
        for prefix in [
            "<?xml version='1.1'?>",
            "<?xml version='1.0' encoding='ISO-8859-1'?>",
            "<?xml version='1.0' custom='no'?>",
            "<?xml version='1.0' encoding='UTF-8' encoding='UTF-8'?>",
        ] {
            let bad = format!("{prefix}{OPEN}{CLOSE}");
            assert!(parse(bad.as_bytes(), Location::SharedRun).is_err());
        }
        assert!(parse(b"\xff\xfe\x00", Location::SharedRun).is_err());
    }

    #[test]
    fn enforces_independent_byte_depth_node_attribute_and_configuration_limits() {
        let over = vec![b' '; MAX_BYTES as usize + 1];
        assert!(parse(&over, Location::SharedRun)
            .unwrap_err()
            .to_string()
            .contains("512 KiB"));
        for (body, expected) in [
            (
                "<a>".repeat(MAX_DEPTH) + &"</a>".repeat(MAX_DEPTH),
                "nesting limit",
            ),
            ("<a/>".repeat(MAX_EVENTS), "node limit"),
            (
                "<configuration/>".repeat(MAX_CONFIGURATIONS + 1),
                "configuration count limit",
            ),
            (
                format!(
                    "<a {}/>",
                    (0..=MAX_ATTRIBUTES)
                        .map(|i| format!("k{i}='fixture' "))
                        .collect::<String>()
                ),
                "attribute limit",
            ),
        ] {
            assert!(
                parse(&root(&body), Location::SharedRun)
                    .unwrap_err()
                    .to_string()
                    .contains(expected),
                "{expected}"
            );
        }
    }
}
