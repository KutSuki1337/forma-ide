//! Phase 2 view over the immutable, normalized editor snapshot. A colored
//! interval projects to its physical hull in that snapshot, not onto disk
//! bytes or a rewritten buffer. Inside C++ raw strings the scanner instead
//! consumes the original delimiter and contents.
use super::Dialect;
use crate::{active, Error};
use std::{borrow::Cow, ops::Range, sync::atomic::AtomicBool};

pub(super) const CHECK_BYTES: usize = 2048;

pub(super) fn horizontal(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | 0x0b | 0x0c)
}

pub(super) struct Spliced<'a> {
    pub(super) original: &'a str,
    pub(super) text: Cow<'a, str>,
    // One origin per retained byte, allocated only when a splice occurs.
    origin: Vec<u32>,
    // In strict C23, backslash + horizontal whitespace + LF is not a
    // splice, but common toolchains treat it as an extension. Refuse to
    // guess its lexical effect (even inside a comment or literal).
    pub(super) uncertain: Option<Range<usize>>,
}

impl<'a> Spliced<'a> {
    pub(super) fn new(
        original: &'a str,
        dialect: Dialect,
        cancel: &AtomicBool,
    ) -> Result<Self, Error> {
        let bytes = original.as_bytes();
        let mut mapped = None::<(String, Vec<u32>)>;
        let mut uncertain = None;
        let (mut segment, mut at, mut check) = (0, 0, CHECK_BYTES);
        while at < bytes.len() {
            if at >= check {
                active(cancel)?;
                check = at + CHECK_BYTES;
            }
            if bytes[at] == b'\\' {
                let mut next = at + 1;
                while bytes.get(next).copied().is_some_and(horizontal) {
                    next += 1;
                    if next >= check {
                        active(cancel)?;
                        check = next + CHECK_BYTES;
                    }
                }
                if bytes.get(next) == Some(&b'\n') {
                    if dialect == Dialect::C && next != at + 1 {
                        uncertain = Some(at..next + 1);
                        break;
                    }
                    let mapping = mapped.get_or_insert_with(|| {
                        (
                            String::with_capacity(bytes.len()),
                            Vec::with_capacity(bytes.len()),
                        )
                    });
                    Self::push(mapping, original, segment..at, cancel)?;
                    // Only the last backslash of a physical line can be
                    // removed. Never reinterpret the already emitted prefix.
                    at = next + 1;
                    segment = at;
                    continue;
                }
                // Any horizontal run just examined contains no backslashes.
                // Leave it in the segment without iterating those bytes twice.
                at = next;
            } else {
                at += 1;
            }
        }
        let (text, origin) = if let Some(mut mapping) = mapped {
            Self::push(&mut mapping, original, segment..at, cancel)?;
            (Cow::Owned(mapping.0), mapping.1)
        } else {
            (Cow::Borrowed(&original[..at]), Vec::new())
        };
        active(cancel)?;
        Ok(Self {
            original,
            text,
            origin,
            uncertain,
        })
    }

    fn push(
        out: &mut (String, Vec<u32>),
        original: &str,
        range: Range<usize>,
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        active(cancel)?;
        out.0.push_str(&original[range.clone()]);
        for start in range.clone().step_by(CHECK_BYTES) {
            active(cancel)?;
            out.1
                .extend((start as u32)..(start + CHECK_BYTES).min(range.end) as u32);
        }
        Ok(())
    }

    pub(super) fn byte(&self, at: usize) -> usize {
        if matches!(self.text, Cow::Borrowed(_)) {
            at
        } else {
            self.origin.get(at).map_or_else(
                || {
                    self.uncertain
                        .as_ref()
                        .map_or(self.original.len(), |r| r.start)
                },
                |&b| b as usize,
            )
        }
    }

    pub(super) fn span(&self, range: Range<usize>) -> Range<usize> {
        let start = self.byte(range.start);
        if range.is_empty() {
            start..start
        } else {
            start..self.byte(range.end - 1) + 1
        }
    }

    pub(super) fn resume_at(&self, physical: usize) -> usize {
        if matches!(self.text, Cow::Borrowed(_)) {
            physical
        } else {
            self.origin.partition_point(|&b| (b as usize) < physical)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_byte_hulls_and_unspliced_boundaries_are_exact() {
        let go = AtomicBool::new(false);
        let raw = "猫\\\nβ\\\n n\\ \t\n3";
        let c = Spliced::new(raw, Dialect::C, &go).unwrap();
        assert_eq!(c.text, "猫β n");
        assert_eq!(&raw[c.span(0..5)], "猫\\\nβ");
        assert_eq!(&raw[c.span(5..7)], " n");
        assert_eq!(&raw[c.uncertain.clone().unwrap()], "\\ \t\n");
        assert_eq!(c.byte(c.text.len()), c.uncertain.unwrap().start);
        let cpp = Spliced::new(raw, Dialect::Cpp, &go).unwrap();
        assert_eq!(cpp.text, "猫β n3");
        assert_eq!(cpp.resume_at(raw.find('3').unwrap()), 7);
        // An earlier backslash left adjacent to LF by a splice is not
        // eligible for a second pass.
        let exact = Spliced::new("x\\\\\n\ny", Dialect::Cpp, &go).unwrap();
        assert_eq!(exact.text, "x\\\ny");
    }
}
