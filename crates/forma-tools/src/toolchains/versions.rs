use super::{Tool, Version};

pub(super) fn parse(tool: Tool, stdout: &[u8], stderr: &[u8]) -> Option<Version> {
    let out = stream(tool, stdout);
    let err = stream(tool, stderr);
    match (out, err) {
        (Some(left), Some(right)) if left != right => None,
        (Some(version), _) | (None, Some(version)) => Some(version),
        (None, None) => None,
    }
}

fn stream(tool: Tool, bytes: &[u8]) -> Option<Version> {
    let line = bytes.split(|&byte| byte == b'\n').find_map(|line| {
        let line = trim_ascii(line);
        (!line.is_empty()).then_some(line)
    })?;
    if line.len() > 256 {
        return None;
    }
    let line = std::str::from_utf8(line).ok()?;
    let prefix = match tool {
        Tool::Rustc => "rustc ",
        Tool::Cargo => "cargo ",
        Tool::Python => "Python ",
        Tool::Cmake => "cmake version ",
        Tool::Make => "GNU Make ",
        Tool::Node => "v",
        Tool::Ninja | Tool::Npm => "",
    };
    let rest = line.strip_prefix(prefix)?;
    let mut fields = rest.split_ascii_whitespace();
    let candidate = fields.next()?;
    if matches!(tool, Tool::Node | Tool::Npm | Tool::Ninja) && fields.next().is_some() {
        return None;
    }
    let (number, qualifier_omitted) = bounded_number(candidate)?;
    Some(Version {
        tool,
        number,
        qualifier_omitted,
    })
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let last = bytes
        .iter()
        .rposition(|byte| !byte.is_ascii_whitespace())
        .map_or(first, |last| last + 1);
    &bytes[first..last]
}

fn bounded_number(candidate: &str) -> Option<(String, bool)> {
    if candidate.len() > 96
        || !candidate
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
    {
        return None;
    }
    let bytes = candidate.as_bytes();
    let mut end = 0;
    let mut components = 0;
    loop {
        let start = end;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if !(1..=6).contains(&(end - start)) || components >= 4 {
            return None;
        }
        components += 1;
        if bytes.get(end) != Some(&b'.') || !bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
            break;
        }
        end += 1;
    }
    if components < 2 {
        return None;
    }
    let suffix = &candidate[end..];
    if suffix.is_empty() || known_suffix(suffix) {
        Some((candidate.to_string(), false))
    } else if suffix.starts_with(['-', '+', '.']) {
        // Genuine tools can append distribution/build identifiers. Retain the
        // numeric version, but do not expose arbitrary executable output.
        Some((candidate[..end].to_string(), true))
    } else {
        None
    }
}

fn known_suffix(suffix: &str) -> bool {
    [
        "-nightly",
        "-snapshot",
        "-alpha",
        "-beta",
        "-dev",
        "-rc",
        ".dev",
        "rc",
        "a",
        "b",
    ]
    .into_iter()
    .any(|label| {
        let Some(number) = suffix.strip_prefix(label) else {
            return false;
        };
        if number.is_empty() {
            return label.starts_with('-');
        }
        let number = number.strip_prefix('.').unwrap_or(number);
        !number.is_empty() && number.len() <= 3 && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_real_publisher_formats_and_keeps_raw_output_out_of_versions() {
        for (tool, output, number) in [
            (
                Tool::Rustc,
                "rustc 1.91.1 (ed61cf7d2 2025-11-07)\n",
                "1.91.1",
            ),
            (
                Tool::Cargo,
                "cargo 1.91.1 (ea2d97820 2025-10-10)\n",
                "1.91.1",
            ),
            (Tool::Python, "Python 3.14.0rc1\r\n", "3.14.0rc1"),
            (
                Tool::Cmake,
                "cmake version 4.1.0-rc3\n\nCMake suite\n",
                "4.1.0-rc3",
            ),
            (Tool::Ninja, "1.11.1\n", "1.11.1"),
            (Tool::Make, "GNU Make 4.4.1\nBuilt for x86_64\n", "4.4.1"),
            (Tool::Node, "v22.1.0-nightly\n", "22.1.0-nightly"),
            (Tool::Npm, "10.9.4\n", "10.9.4"),
        ] {
            let v = parse(tool, output.as_bytes(), b"").unwrap();
            assert_eq!(v.number, number);
            assert!(!v.qualifier_omitted);
        }
        let version = parse(Tool::Ninja, b"1.11.1.git.kitware.test\n", b"").unwrap();
        assert_eq!(version.number, "1.11.1");
        assert!(version.qualifier_omitted);
        assert_eq!(
            parse(Tool::Python, b"", b"Python 3.12.1\n").unwrap().number,
            "3.12.1"
        );
        assert!(parse(Tool::Node, b"v1.2.3\n", b"v1.2.4\n").is_none());
        assert!(parse(Tool::Node, b"\x1b[31mv1.2.3\n", b"").is_none());
        assert!(parse(Tool::Npm, b"10.9.4 unexpected\n", b"").is_none());
        assert!(parse(Tool::Cargo, b"rustc 1.91.1\n", b"").is_none());
    }
}
