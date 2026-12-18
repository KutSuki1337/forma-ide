use std::io;

use super::{
    Commit, DiffEntry, EntryKind, GitPath, Status, StatusEntry, MAX_COMMITS, MAX_PATH, MAX_RECORDS,
};

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed or oversized Git machine output",
    )
}

pub(super) fn supports_no_fsmonitor(output: &[u8]) -> bool {
    let Some(version) = std::str::from_utf8(output)
        .ok()
        .and_then(|s| s.strip_prefix("git version "))
        .and_then(|s| s.split_whitespace().next())
    else {
        return false;
    };
    let mut fields = version.split('.');
    let major = fields.next().and_then(|s| s.parse::<u32>().ok());
    let minor = fields.next().and_then(|s| s.parse::<u32>().ok());
    matches!((major, minor), (Some(2), Some(36..)) | (Some(3..), Some(_)))
}

pub(super) fn fields(bytes: &[u8]) -> io::Result<impl Iterator<Item = &[u8]>> {
    if !bytes.is_empty() && bytes.last() != Some(&0) {
        return Err(malformed());
    }
    let count = bytes.iter().filter(|&&b| b == 0).count();
    if count > MAX_RECORDS * 3 + 16 {
        return Err(malformed());
    }
    Ok(bytes.split(|&b| b == 0).take(count))
}

pub(super) fn object_id(bytes: &[u8]) -> io::Result<String> {
    if !matches!(bytes.len(), 40 | 64) || !bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(malformed());
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| malformed())
}

fn path(bytes: &[u8]) -> io::Result<GitPath> {
    if bytes.is_empty() || bytes.len() > MAX_PATH || bytes.contains(&0) {
        return Err(malformed());
    }
    Ok(GitPath(bytes.to_vec()))
}

fn xy(bytes: &[u8]) -> io::Result<(char, char)> {
    if let [a, b] = bytes {
        let valid = |c: &u8| matches!(c, b'.' | b'M' | b'T' | b'A' | b'D' | b'R' | b'C' | b'U');
        if valid(a) && valid(b) {
            return Ok((char::from(*a), char::from(*b)));
        }
    }
    Err(malformed())
}

fn tokens<const N: usize>(record: &[u8]) -> io::Result<[&[u8]; N]> {
    let v: Vec<_> = record.splitn(N, |&b| b == b' ').collect();
    v.try_into().map_err(|_| malformed())
}

pub(super) fn status(output: &[u8]) -> io::Result<Status> {
    let mut result = Status {
        branch: None,
        detached: false,
        head: None,
        entries: Vec::new(),
    };
    let mut records = fields(output)?;
    while let Some(record) = records.next() {
        let (kind, (index, worktree), target, original_path, similarity) = match record.get(..2) {
            Some(b"# ") => {
                if let Some(value) = record.strip_prefix(b"# branch.head ") {
                    if value == b"(detached)" {
                        result.detached = true;
                    } else {
                        result.branch = Some(path(value)?);
                    }
                } else if let Some(value) = record.strip_prefix(b"# branch.oid ") {
                    if value != b"(initial)" {
                        result.head = Some(object_id(value)?);
                    }
                }
                // Porcelain v2 permits adding branch headers over time. Do
                // not pass unknown headers (e.g. upstream names) to the UI.
                continue;
            }
            Some(b"1 ") => {
                let t = tokens::<9>(record)?;
                (EntryKind::Tracked, xy(t[1])?, t[8], None, None)
            }
            Some(b"2 ") => {
                let t = tokens::<10>(record)?;
                let score = t[8]
                    .strip_prefix(b"R")
                    .or_else(|| t[8].strip_prefix(b"C"))
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|b| b.parse::<u8>().ok())
                    .filter(|score| *score <= 100)
                    .ok_or_else(malformed)?;
                (
                    EntryKind::RenameOrCopy,
                    xy(t[1])?,
                    t[9],
                    Some(path(records.next().ok_or_else(malformed)?)?),
                    Some(score),
                )
            }
            Some(b"u ") => {
                let t = tokens::<11>(record)?;
                (EntryKind::Unmerged, xy(t[1])?, t[10], None, None)
            }
            Some(b"? ") => (EntryKind::Untracked, ('?', '?'), &record[2..], None, None),
            _ => return Err(malformed()),
        };
        result.entries.push(StatusEntry {
            kind,
            index,
            worktree,
            path: path(target)?,
            original_path,
            similarity,
        });
        if result.entries.len() > MAX_RECORDS {
            return Err(malformed());
        }
    }
    Ok(result)
}

pub(super) fn log(output: &[u8]) -> io::Result<Vec<Commit>> {
    let mut commits = Vec::new();
    let mut records = fields(output)?;
    while let Some(hash) = records.next() {
        let parents = records.next().ok_or_else(malformed)?;
        let parents = if parents.is_empty() {
            Vec::new()
        } else {
            let ids = parents
                .split(|&b| b == b' ')
                .map(object_id)
                .collect::<io::Result<Vec<_>>>()?;
            if ids.len() > 128 {
                return Err(malformed());
            }
            ids
        };
        let time = records.next().ok_or_else(malformed)?;
        let unix_seconds = std::str::from_utf8(time)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(malformed)?;
        let subject = records.next().ok_or_else(malformed)?;
        if subject.len() > MAX_PATH || commits.len() >= MAX_COMMITS {
            return Err(malformed());
        }
        commits.push(Commit {
            oid: object_id(hash)?,
            parents,
            unix_seconds,
            subject: subject.to_vec(),
        });
    }
    Ok(commits)
}

fn count(value: &[u8]) -> io::Result<Option<u64>> {
    if value == b"-" {
        return Ok(None);
    }
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return Err(malformed());
    }
    Ok(Some(
        std::str::from_utf8(value)
            .ok()
            .and_then(|s| s.parse().ok())
            .ok_or_else(malformed)?,
    ))
}

pub(super) fn diff(output: &[u8]) -> io::Result<Vec<DiffEntry>> {
    let mut entries = Vec::new();
    let mut records = fields(output)?;
    while let Some(row) = records.next() {
        let mut cols = row.splitn(3, |&c| c == b'\t');
        let inserted = count(cols.next().ok_or_else(malformed)?)?;
        let deleted = count(cols.next().ok_or_else(malformed)?)?;
        if inserted.is_some() != deleted.is_some() {
            return Err(malformed());
        }
        let name = cols.next().ok_or_else(malformed)?;
        let (original_path, path) = if name.is_empty() {
            // numstat -z rename record: counts, TAB, NUL, origin NUL, target NUL.
            (
                Some(path(records.next().ok_or_else(malformed)?)?),
                path(records.next().ok_or_else(malformed)?)?,
            )
        } else {
            (None, path(name)?)
        };
        entries.push(DiffEntry {
            path,
            original_path,
            inserted,
            deleted,
        });
        if entries.len() > MAX_RECORDS {
            return Err(malformed());
        }
    }
    Ok(entries)
}

pub(super) fn display(bytes: &[u8], multiline: bool) -> String {
    fn append(text: &str, result: &mut String, multiline: bool) {
        for ch in text.chars() {
            if multiline && matches!(ch, '\n' | '\t') {
                result.push(ch);
            } else if !multiline && ch == '\\' {
                result.push_str("\\\\");
            } else if ch.is_control()
                || matches!(ch,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            {
                result.extend(ch.escape_default());
            } else {
                result.push(ch);
            }
        }
    }
    let mut result = String::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                append(valid, &mut result, multiline);
                break;
            }
            Err(error) => {
                let before = error.valid_up_to();
                // try from_utf8 again rather than use an unchecked conversion.
                if let Ok(valid) = std::str::from_utf8(&rest[..before]) {
                    append(valid, &mut result, multiline);
                }
                let end = before + error.error_len().unwrap_or(rest.len() - before);
                for byte in &rest[before..end] {
                    result.extend(std::ascii::escape_default(*byte).map(char::from));
                }
                rest = &rest[end..];
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_incomplete_records_without_inventing_status() {
        for malformed_status in [
            &b"? test"[..],
            b"2 R. N... x y z sha sha R100 new\x00",
            b"u XX short\x00",
        ] {
            assert!(status(malformed_status).is_err());
        }
        assert!(diff(b"1\t-\tfile\x00").is_err());
        assert!(diff(b"1\t0\t\x00old\x00").is_err());
        assert!(log(b"short\x00\x00123\x00subject\x00").is_err());
    }
    #[test]
    fn display_preserves_path_byte_distinctions_and_renders_controls() {
        assert_eq!(display(b"name\n\xff\\", false), "name\\n\\xff\\\\");
        let text = display("中文\u{202e}\x1b[34m\n".as_bytes(), true);
        assert!(text.contains("中文") && text.contains("\\u{202e}") && !text.contains('\x1b'));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn fail_closed_on_versions_that_can_invoke_the_false_hook() {
        assert!(supports_no_fsmonitor(b"git version 2.36.0\n"));
        assert!(supports_no_fsmonitor(
            b"git version 2.39.5 (Apple Git-154)\n"
        ));
        assert!(supports_no_fsmonitor(b"git version 2.53.0.windows.1\r\n"));
        assert!(!supports_no_fsmonitor(b"git version 2.35.1\n"));
        assert!(!supports_no_fsmonitor(b"unknown version\n"));
    }
}
