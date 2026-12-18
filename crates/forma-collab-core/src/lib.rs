//! An in-memory authority for one collaborative UTF-8 document.
//! This is not a network authentication mechanism. A connection layer must
//! authenticate the principal before obtaining and using a local Client id.
#![forbid(unsafe_code)]
pub mod transport;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::ops::Range;

const MAX_TEXT: usize = 8 * 1024 * 1024;
const MAX_INSERT: usize = 128 * 1024;
const MAX_CLIENTS: usize = 64;
const HISTORY: usize = 1024;

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Client(u64);

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Editor,
    Viewer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub revision: u64,
    pub sequence: u64,
    pub range: Range<usize>,
    pub insert: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub revision: u64,
    pub range: Range<usize>,
    pub inserted_bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Revoked,
    ReadOnly,
    Limit,
    Conflict,
    Outdated,
    InvalidRange,
    BadSequence,
    RevisionAhead,
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Revoked => "collaboration permission was revoked",
            Self::ReadOnly => "viewer cannot edit",
            Self::Limit => "collaboration session exceeds its safety limit",
            Self::Conflict => "change overlaps another edit; reload before retrying",
            Self::Outdated => "revision no longer retained; reload before retrying",
            Self::InvalidRange => "invalid UTF-8 range",
            Self::BadSequence => "invalid collaboration sequence",
            Self::RevisionAhead => "revision is newer than session",
        })
    }
}
impl std::error::Error for Error {}

struct Participant {
    role: Role,
    last: Option<(Edit, Applied)>,
}

struct Change {
    receipt: Applied,
    previous_len: usize,
}

pub struct Authority {
    text: String,
    max_text: usize,
    revision: u64,
    sequence: u64,
    recent: VecDeque<Change>,
    participants: BTreeMap<Client, Participant>,
}

impl Authority {
    pub fn new(text: String) -> Result<Self, Error> {
        Self::with_limit(text, MAX_TEXT)
    }

    fn with_limit(text: String, limit: usize) -> Result<Self, Error> {
        let max_text = limit.min(MAX_TEXT);
        if text.len() > max_text {
            return Err(Error::Limit);
        }
        Ok(Self {
            text,
            max_text,
            revision: 0,
            sequence: 0,
            recent: VecDeque::new(),
            participants: BTreeMap::new(),
        })
    }

    /// Call only from the session organizer's authenticated action.
    pub fn accept(&mut self, role: Role) -> Result<Client, Error> {
        if self.participants.len() == MAX_CLIENTS {
            return Err(Error::Limit);
        }
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        let client = Client(self.sequence);
        self.participants
            .insert(client, Participant { role, last: None });
        Ok(client)
    }

    pub fn revoke(&mut self, client: Client) -> bool {
        self.participants.remove(&client).is_some()
    }

    /// A reconnect is authorized against current roles; revoked ids never read.
    pub fn snapshot(&self, client: Client) -> Result<(u64, &str), Error> {
        self.participants.get(&client).ok_or(Error::Revoked)?;
        Ok((self.revision, &self.text))
    }

    /// Rebase disjoint stale edits without dropping another client's input.
    /// True overlaps are explicit conflicts; callers refresh and let the user
    /// reconcile rather than silently choose one author's text.
    pub fn apply(&mut self, client: Client, edit: Edit) -> Result<Applied, Error> {
        let p = self.participants.get_mut(&client).ok_or(Error::Revoked)?;
        if p.role != Role::Editor {
            return Err(Error::ReadOnly);
        }
        if let Some((previous, receipt)) = &p.last {
            if previous.sequence == edit.sequence {
                return if previous == &edit {
                    Ok(receipt.clone())
                } else {
                    Err(Error::BadSequence)
                };
            }
            if previous.sequence.checked_add(1) != Some(edit.sequence) {
                return Err(Error::BadSequence);
            }
        } else if edit.sequence != 1 {
            return Err(Error::BadSequence);
        }
        if edit.insert.len() > MAX_INSERT {
            return Err(Error::Limit);
        }
        if edit.revision > self.revision {
            return Err(Error::RevisionAhead);
        }
        if self.revision - edit.revision > self.recent.len() as u64 {
            return Err(Error::Outdated);
        }
        let mut changes = self
            .recent
            .iter()
            .filter(|x| x.receipt.revision > edit.revision)
            .peekable();
        let base_len = changes.peek().map_or(self.text.len(), |x| x.previous_len);
        let mut span = edit.range.clone();
        if span.start > span.end || span.end > base_len {
            return Err(Error::InvalidRange);
        }
        for change in changes {
            let prior = &change.receipt;
            if prior.range.end <= span.start {
                // Both positions lie after the earlier edit in its old revision.
                let shift = |i: usize| i - prior.range.len() + prior.inserted_bytes;
                span = shift(span.start)..shift(span.end);
            } else if span.end > prior.range.start {
                return Err(Error::Conflict);
            }
        }
        if !self.text.is_char_boundary(span.start) || !self.text.is_char_boundary(span.end) {
            return Err(Error::InvalidRange);
        }
        let previous_len = self.text.len();
        if previous_len - span.len() + edit.insert.len() > self.max_text {
            return Err(Error::Limit);
        }
        let revision = self.revision.checked_add(1).ok_or(Error::Limit)?;
        let receipt = Applied {
            revision,
            range: span.clone(),
            inserted_bytes: edit.insert.len(),
        };
        self.text.replace_range(span, &edit.insert);
        self.revision = revision;
        self.recent.push_back(Change {
            receipt: receipt.clone(),
            previous_len,
        });
        if self.recent.len() > HISTORY {
            self.recent.pop_front();
        }
        p.last = Some((edit, receipt.clone()));
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn change(revision: u64, sequence: u64, range: Range<usize>, insert: &str) -> Edit {
        Edit {
            revision,
            sequence,
            range,
            insert: insert.into(),
        }
    }

    #[test]
    fn disjoint_concurrent_utf8_input_and_exact_retry_are_preserved() {
        let mut host = Authority::new("one two".into()).unwrap();
        let a = host.accept(Role::Editor).unwrap();
        let b = host.accept(Role::Editor).unwrap();
        host.apply(a, change(0, 1, 0..3, "один")).unwrap();
        let stale = change(0, 1, 4..7, "二");
        let p = host.apply(b, stale.clone()).unwrap();
        assert_eq!(host.apply(b, stale).unwrap(), p);
        assert_eq!(host.snapshot(a).unwrap(), (2, "один 二"));
        assert_eq!(host.snapshot(b).unwrap(), (2, "один 二"));
        assert_eq!(
            host.apply(b, change(0, 1, 4..7, "bad")),
            Err(Error::BadSequence)
        );
    }

    #[test]
    fn conflict_and_malformed_boundaries_do_not_mutate() {
        let mut host = Authority::new("abcde".into()).unwrap();
        let a = host.accept(Role::Editor).unwrap();
        let b = host.accept(Role::Editor).unwrap();
        host.apply(a, change(0, 1, 1..3, "аб")).unwrap();
        assert_eq!(
            host.apply(b, change(0, 1, 2..4, "bad")),
            Err(Error::Conflict)
        );
        assert_eq!(
            host.apply(b, change(1, 1, 2..3, "bad")),
            Err(Error::InvalidRange)
        );
        assert_eq!(host.snapshot(b).unwrap(), (1, "aабde"));
        host.apply(b, change(1, 1, 5..7, "!")).unwrap();
        assert_eq!(host.snapshot(a).unwrap(), (2, "aаб!"));
    }

    #[test]
    fn viewer_and_revoked_principal_cannot_mutate() {
        let mut host = Authority::new("a".into()).unwrap();
        let editor = host.accept(Role::Editor).unwrap();
        let viewer = host.accept(Role::Viewer).unwrap();
        assert_eq!(
            host.apply(viewer, change(0, 1, 0..1, "bad")),
            Err(Error::ReadOnly)
        );
        assert!(host.revoke(editor));
        assert_eq!(host.snapshot(editor), Err(Error::Revoked));
        assert_eq!(
            host.apply(editor, change(0, 1, 0..1, "bad")),
            Err(Error::Revoked)
        );
        assert_eq!(host.snapshot(viewer).unwrap().1, "a");
    }

    #[test]
    fn bounded_history_expires_stale_clients_without_losing_text() {
        let mut host = Authority::new(String::new()).unwrap();
        let a = host.accept(Role::Editor).unwrap();
        let b = host.accept(Role::Editor).unwrap();
        for seq in 1..=(HISTORY as u64 + 1) {
            host.apply(a, change(seq - 1, seq, 0..0, "x")).unwrap();
        }
        assert_eq!(
            host.apply(b, change(0, 1, 0..0, "bad")),
            Err(Error::Outdated)
        );
        assert_eq!(host.snapshot(b).unwrap().1.len(), HISTORY + 1);
    }
}
