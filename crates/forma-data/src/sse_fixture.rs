//! Offline metadata-only inspection of a bounded UTF-8 SSE fixture. This is
//! an event framing parser, not an HTTP EventSource or a network client.
use crate::fixture_input::{self, Fixture};
use serde_json::json;
use std::fmt;
use std::io::Read;
use std::path::Path;

pub const MAX_FIXTURE_BYTES: usize = 256 * 1024;
pub const MAX_LINE_BYTES: usize = 8 * 1024;
pub const MAX_EVENT_DATA_BYTES: usize = 16 * 1024;
pub const MAX_EVENTS: usize = 128;
pub const MAX_REPORT_BYTES: usize = 64 * 1024;
const UTF8_BOM: [u8; 3] = [0xef, 0xbb, 0xbf];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidPath,
    NotRegularFile,
    InputChanged,
    ReadFailed,
    InvalidUtf8,
    FixtureLimit,
    LineLimit,
    EventLimit,
    EventDataLimit,
    ReportLimit,
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidPath => {
                "expected an explicit fixture path without links, traversal or a URL"
            }
            Self::NotRegularFile => "SSE fixture must be an ordinary file without aliases",
            Self::InputChanged => "SSE fixture changed while being inspected",
            Self::ReadFailed => "could not read the selected SSE fixture",
            Self::InvalidUtf8 => "SSE fixture is not strict UTF-8",
            Self::FixtureLimit => "SSE fixture exceeds 256 KiB",
            Self::LineLimit => "SSE fixture line exceeds 8 KiB",
            Self::EventLimit => "SSE fixture contains more than 128 complete events",
            Self::EventDataLimit => "SSE fixture event data exceeds 16 KiB",
            Self::ReportLimit => "SSE fixture report exceeds 64 KiB",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct EventSummary {
    pub(crate) custom: bool,
    pub(crate) data_lines: usize,
    pub(crate) data_bytes: usize,
}

/// The wire and debug views contain metadata only. Arbitrary names, IDs,
/// fields, payloads, comments and paths are never retained in this result.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    bytes: usize,
    events: Vec<EventSummary>,
    comment_lines: usize,
    ignored_field_lines: usize,
    id_fields: usize,
    retry_fields: usize,
    discarded_incomplete_tail: bool,
}
impl Inspection {
    pub fn to_json(&self) -> Result<Vec<u8>, Error> {
        let events = self
            .events
            .iter()
            .enumerate()
            .map(|(i, event)| {
                json!({
                    "index":i + 1,
                    "event_kind":if event.custom { "custom" } else { "message" },
                    "data_lines":event.data_lines,
                    "data_bytes":event.data_bytes,
                })
            })
            .collect::<Vec<_>>();
        let data = serde_json::to_vec(&json!({
            "format":"forma-sse-fixture-summary", "version":1,
            "fixture_bytes":self.bytes,
            "events":events,
            "comment_lines":self.comment_lines,
            "ignored_field_lines":self.ignored_field_lines,
            "id_fields":self.id_fields,
            "retry_fields":self.retry_fields,
            "discarded_incomplete_tail":self.discarded_incomplete_tail,
            "payloads_included":false,
        }))
        .map_err(|_| Error::ReportLimit)?;
        if data.len() + 1 > MAX_REPORT_BYTES {
            return Err(Error::ReportLimit);
        }
        Ok(data)
    }
}

/// Inspect one explicitly chosen file, without DNS, HTTP, stdout payloads,
/// directory discovery, credential lookups or persistence. Parent directories
/// and the leaf are opened using no-follow handles. Only a stable, bounded
/// ordinary file is expected; filesystem I/O is not hard real-time and the
/// program cannot determine whether a disk is backed by a remote mount.
pub fn inspect_file(path: impl AsRef<Path>) -> Result<Inspection, Error> {
    let mut fixture = Fixture::open(path.as_ref(), MAX_FIXTURE_BYTES)?;
    // Do not expand empty OS pseudo-files. An empty ordinary fixture is valid.
    let inspected = if fixture.is_empty() {
        Inspection::default()
    } else {
        inspect_reader(fixture.reader())?
    };
    fixture.verify_consumed(inspected.bytes)?;
    Ok(inspected)
}

impl From<fixture_input::Error> for Error {
    fn from(error: fixture_input::Error) -> Self {
        match error {
            fixture_input::Error::InvalidPath => Self::InvalidPath,
            fixture_input::Error::NotRegularFile => Self::NotRegularFile,
            fixture_input::Error::InputChanged => Self::InputChanged,
            fixture_input::Error::ReadFailed => Self::ReadFailed,
            fixture_input::Error::TooLarge => Self::FixtureLimit,
        }
    }
}

fn inspect_reader(input: impl Read) -> Result<Inspection, Error> {
    let mut input = input.take(MAX_FIXTURE_BYTES as u64 + 1);
    let mut decoder = Decoder::default();
    let mut chunk = [0; 4096];
    loop {
        let n = input.read(&mut chunk).map_err(|_| Error::ReadFailed)?;
        if n == 0 {
            break;
        }
        if decoder.bytes_seen() + n > MAX_FIXTURE_BYTES {
            return Err(Error::FixtureLimit);
        }
        let mut bytes = &chunk[..n];
        while let Some(event) = decoder.next_event(&mut bytes)? {
            decoder.report.events.push(event);
        }
    }
    decoder.report.discarded_incomplete_tail = decoder.finish()?;
    Ok(decoder.report)
}

/// Shared incremental framing for file and transport. A pull stops at one
/// complete metadata record so the transport can publish it before EOF and
/// before parsing any later bytes from the same HTTP frame.
#[derive(Default)]
pub(crate) struct Decoder {
    report: Inspection,
    event: EventSummary,
    line: Vec<u8>,
    skip_lf: bool,
    block_nonempty: bool,
    bom_prefix: usize,
    bom_resolved: bool,
    completed: usize,
}
impl Decoder {
    pub(crate) fn bytes_seen(&self) -> usize {
        self.report.bytes
    }

    pub(crate) fn next_event(
        &mut self,
        remaining: &mut &[u8],
    ) -> Result<Option<EventSummary>, Error> {
        while let Some((&byte, rest)) = remaining.split_first() {
            if self.report.bytes == MAX_FIXTURE_BYTES {
                return Err(Error::FixtureLimit);
            }
            *remaining = rest;
            self.report.bytes += 1;
            if !self.bom_resolved {
                if UTF8_BOM[self.bom_prefix] == byte {
                    self.bom_prefix += 1;
                    self.bom_resolved = self.bom_prefix == UTF8_BOM.len();
                    continue;
                }
                // Possible BOM bytes are never line endings; if the prefix
                // diverges, those bytes are ordinary input to the first line.
                self.line.extend_from_slice(&UTF8_BOM[..self.bom_prefix]);
                self.bom_resolved = true;
            }
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\n' | b'\r' => {
                    let complete = self.finish_line()?;
                    self.line.clear();
                    self.skip_lf = byte == b'\r';
                    if complete.is_some() {
                        return Ok(complete);
                    }
                }
                _ if self.line.len() == MAX_LINE_BYTES => return Err(Error::LineLimit),
                _ => self.line.push(byte),
            }
        }
        Ok(None)
    }

    /// EOF does not deliver a record. Report an incomplete block, and still
    /// reject malformed UTF-8 rather than quietly ignoring a broken tail.
    pub(crate) fn finish(&self) -> Result<bool, Error> {
        if !self.bom_resolved && self.bom_prefix != 0 {
            return Err(Error::InvalidUtf8);
        }
        std::str::from_utf8(&self.line).map_err(|_| Error::InvalidUtf8)?;
        Ok(!self.line.is_empty() || self.block_nonempty)
    }

    fn finish_line(&mut self) -> Result<Option<EventSummary>, Error> {
        let line = std::str::from_utf8(&self.line).map_err(|_| Error::InvalidUtf8)?;
        if line.is_empty() {
            let event = std::mem::take(&mut self.event);
            self.block_nonempty = false;
            if event.data_lines != 0 {
                if self.completed == MAX_EVENTS {
                    return Err(Error::EventLimit);
                }
                self.completed += 1;
                return Ok(Some(event));
            }
            return Ok(None);
        }
        self.block_nonempty = true;
        if line.starts_with(':') {
            self.report.comment_lines += 1;
            return Ok(None);
        }
        let (field, value) = line.split_once(':').map_or((line, ""), |(field, tail)| {
            (field, tail.strip_prefix(' ').unwrap_or(tail))
        });
        match field {
            "event" => self.event.custom = !value.is_empty() && value != "message",
            "data" => {
                self.event.data_bytes += value.len() + usize::from(self.event.data_lines != 0);
                self.event.data_lines += 1;
                if self.event.data_bytes > MAX_EVENT_DATA_BYTES {
                    return Err(Error::EventDataLimit);
                }
            }
            // Count syntactically valid fields but keep no ID state, retry
            // delay, literal event name, or data. No effects are performed.
            "id" if !value.contains('\0') => self.report.id_fields += 1,
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                self.report.retry_fields += 1
            }
            _ => self.report.ignored_field_lines += 1,
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io};

    struct Fragmented<'a> {
        left: &'a [u8],
        chunk: usize,
    }
    impl Read for Fragmented<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.chunk.min(out.len());
            self.left.read(&mut out[..n])
        }
    }

    #[test]
    fn byte_fragmentation_keeps_bom_utf8_and_crlf_framing() {
        let fixture = "\u{feff}: fixture\r\nevent: update\rid: item\r\nretry: 0007\n\
                data:  лёд\r\ndata: split: once\r\n\r\n\
                DATA: ignored\ndata\nid: bad\0id\nretry: 1 2\n\r\n\
                data:last incomplete \u{2603}";
        let exact = inspect_reader(fixture.as_bytes()).unwrap();
        assert_eq!(
            inspect_reader(Fragmented {
                left: fixture.as_bytes(),
                chunk: 1
            })
            .unwrap(),
            exact
        );
        assert_eq!(
            inspect_reader(Fragmented {
                left: fixture.as_bytes(),
                chunk: 7
            })
            .unwrap(),
            exact
        );
        assert_eq!(exact.bytes, fixture.len());
        assert_eq!(exact.comment_lines, 1);
        assert_eq!(exact.ignored_field_lines, 3);
        assert_eq!(exact.id_fields, 1);
        assert_eq!(exact.retry_fields, 1);
        assert_eq!(
            exact.events,
            [
                EventSummary {
                    custom: true,
                    data_lines: 2,
                    data_bytes: " лёд\nsplit: once".len()
                },
                EventSummary {
                    custom: false,
                    data_lines: 1,
                    data_bytes: 0
                },
            ]
        );
        assert!(exact.discarded_incomplete_tail);
        let rendered = String::from_utf8(exact.to_json().unwrap()).unwrap();
        for private in [
            "лёд",
            "split: once",
            "item",
            "update",
            "last incomplete",
            "ignored\"",
        ] {
            assert!(!rendered.contains(private));
        }
    }

    #[test]
    fn event_type_resets_and_only_blank_line_dispatches() {
        let fixture = b"event: a\r\revent: b\rdata\revent: message\r\rdata:\r\rdata:a\rdata:b\r";
        let report = inspect_reader(fixture.as_slice()).unwrap();
        assert_eq!(
            report.events,
            [
                EventSummary {
                    custom: false,
                    data_lines: 1,
                    data_bytes: 0
                },
                EventSummary {
                    custom: false,
                    data_lines: 1,
                    data_bytes: 0
                },
            ]
        );
        assert!(report.discarded_incomplete_tail);
        assert!(inspect_reader(b"data: no terminator\n".as_slice())
            .unwrap()
            .events
            .is_empty());
        assert_eq!(
            inspect_reader(b"data:\n\n".as_slice())
                .unwrap()
                .events
                .len(),
            1
        );
        assert_eq!(
            inspect_reader(b"\xef\xbb\xbf".as_slice())
                .unwrap()
                .events
                .len(),
            0
        );
        assert_eq!(
            inspect_reader(b"data: a\n\n: bad \xc3".as_slice()),
            Err(Error::InvalidUtf8)
        );
        assert_eq!(
            inspect_reader(b"\xef\xbb".as_slice()),
            Err(Error::InvalidUtf8)
        );
    }

    #[test]
    fn exact_boundary_limits_reject_without_partial_report() {
        let bytes = vec![b'\n'; MAX_FIXTURE_BYTES];
        assert_eq!(
            inspect_reader(bytes.as_slice()).unwrap().bytes,
            MAX_FIXTURE_BYTES
        );
        assert_eq!(
            inspect_reader(vec![b'\n'; MAX_FIXTURE_BYTES + 1].as_slice()),
            Err(Error::FixtureLimit)
        );
        let mut line = Vec::from(b"data:");
        line.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES - line.len()));
        let mut bound = line.clone();
        bound.extend_from_slice(b"\n\n");
        assert_eq!(
            inspect_reader(bound.as_slice()).unwrap().events[0].data_bytes,
            MAX_LINE_BYTES - 5
        );
        line.push(b'a');
        assert_eq!(inspect_reader(line.as_slice()), Err(Error::LineLimit));
        let mut event = b"data:".to_vec();
        event.extend(std::iter::repeat_n(b'x', MAX_LINE_BYTES - 5));
        event.push(b'\n');
        let mut event = event.repeat(2);
        // Two 8,187-byte values, then a short third value with join bytes.
        event.extend_from_slice(b"data:12345678\n\n");
        assert_eq!(
            inspect_reader(event.as_slice()).unwrap().events[0].data_bytes,
            MAX_EVENT_DATA_BYTES
        );
        let n = event.len();
        event.insert(n - 2, b'x');
        assert_eq!(inspect_reader(event.as_slice()), Err(Error::EventDataLimit));
        assert_eq!(
            inspect_reader(b"data\n\n".repeat(MAX_EVENTS).as_slice())
                .unwrap()
                .events
                .len(),
            128
        );
        assert_eq!(
            inspect_reader(b"data\n\n".repeat(MAX_EVENTS + 1).as_slice()),
            Err(Error::EventLimit)
        );
    }

    #[test]
    fn one_regular_fixture_and_no_url_stdin_or_traversal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        #[cfg(windows)]
        let (root, verbatim_root) = {
            use std::path::{Component, PathBuf, Prefix};

            // canonicalize resolves temp-directory aliases, but on Windows it
            // gives ordinary drives the rejected extended-length prefix.
            // Convert only this owned test directory, not inspector input.
            assert!(
                matches!(root.components().next(), Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::VerbatimDisk(_))),
                "expected an extended-length local drive for the test directory"
            );
            let ordinary = PathBuf::from(root.to_str().unwrap().strip_prefix(r"\\?\").unwrap());
            assert!(
                ordinary.canonicalize().is_ok_and(|same| same == root),
                "ordinary test path must identify the owned temp directory"
            );
            (ordinary, root)
        };
        let name = "Эскиз с пробелами.sse";
        let fixture = root.join(name);
        fs::write(&fixture, b"data: fixture\n\n").unwrap();
        #[cfg(windows)]
        assert_eq!(
            inspect_file(verbatim_root.join(name)),
            Err(Error::InvalidPath)
        );
        let initial = fs::metadata(&fixture).unwrap().modified().unwrap();
        assert_eq!(inspect_file(&fixture).unwrap().events.len(), 1);
        assert_eq!(fs::read(&fixture).unwrap(), b"data: fixture\n\n");
        assert_eq!(fs::metadata(&fixture).unwrap().modified().unwrap(), initial);
        assert_eq!(
            inspect_file("https://example.invalid/test"),
            Err(Error::InvalidPath)
        );
        assert_eq!(inspect_file("-"), Err(Error::InvalidPath));
        assert_eq!(
            inspect_file(root.join("../missing.sse")),
            Err(Error::InvalidPath)
        );
        assert_eq!(inspect_file(&root), Err(Error::NotRegularFile));
        let empty = root.join("empty.sse");
        fs::write(&empty, b"").unwrap();
        assert_eq!(inspect_file(&empty).unwrap(), Inspection::default());
    }

    #[cfg(unix)]
    #[test]
    fn final_links_and_linked_ancestors_and_fifo_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("parent");
        fs::create_dir(&parent).unwrap();
        let fixture = parent.join("fixture.sse");
        fs::write(&fixture, b"data: fixture\n\n").unwrap();
        let final_link = root.join("linked.sse");
        let ancestor_link = root.join("alias");
        std::os::unix::fs::symlink(&fixture, &final_link).unwrap();
        std::os::unix::fs::symlink(&parent, &ancestor_link).unwrap();
        assert_eq!(inspect_file(&final_link), Err(Error::NotRegularFile));
        assert_eq!(
            inspect_file(ancestor_link.join("fixture.sse")),
            Err(Error::InvalidPath)
        );
        let hard = root.join("hard.sse");
        fs::hard_link(&fixture, &hard).unwrap();
        assert_eq!(inspect_file(hard), Err(Error::NotRegularFile));
        fs::remove_file(&fixture).unwrap();
        #[cfg(target_os = "linux")]
        {
            let fifo = root.join("fifo.sse");
            rustix::fs::mknodat(
                rustix::fs::CWD,
                &fifo,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR,
                0,
            )
            .unwrap();
            assert_eq!(inspect_file(fifo), Err(Error::NotRegularFile));
        }
    }
}
