//! Exact UTF-8 literal operations over logical editor bytes. No file I/O and
//! no whole-buffer flattening. Match offsets can span multiple rope leaves.
use super::{check_size, Document, Error, Revision};
use crate::rope::Rope;
use std::{
    ops::{ControlFlow, Range},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub const MAX_LITERAL_BYTES: usize = 64 * 1024;
pub const MAX_REPLACE_BYTES: usize = 1024 * 1024;
pub const MAX_LITERAL_MATCHES: usize = 32_768;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchDirection {
    Forward,
    Backward,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchSummary {
    pub count: usize,
    pub first: Option<Range<u64>>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplaceAll {
    /// Non-overlapping matches in the original normalized snapshot.
    pub matches: usize,
    /// False for an absent match or exactly identical query and replacement.
    pub changed: bool,
    /// Position after the first replacement in resulting logical UTF-8 bytes.
    pub caret: Option<u64>,
}

/// A not-yet-committed edit. An expensive search and splice can run against
/// a cloned Document, then the live document applies the plan in one step.
pub struct ReplaceAllPlan {
    base: Arc<Revision>,
    updated: Option<Revision>,
    weight: u64,
    report: ReplaceAll,
}
impl ReplaceAllPlan {
    pub fn report(&self) -> &ReplaceAll {
        &self.report
    }
}
fn active(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

struct Pattern<'a> {
    bytes: &'a [u8],
    prefix: Vec<usize>,
    reverse: bool,
}
impl<'a> Pattern<'a> {
    fn new(needle: &'a str, dir: SearchDirection, cancel: &AtomicBool) -> Result<Self, Error> {
        active(cancel)?;
        if needle.is_empty() || needle.len() > MAX_LITERAL_BYTES {
            return Err(Error::Limit(
                "образец поиска должен занимать от 1 байта до 64 КиБ",
            ));
        }
        if needle.contains('\r') {
            return Err(Error::NonNormalizedNeedle);
        }
        let mut p = Self {
            bytes: needle.as_bytes(),
            prefix: vec![0; needle.len()],
            reverse: dir == SearchDirection::Backward,
        };
        let mut carry = 0;
        for i in 1..p.bytes.len() {
            if i.is_multiple_of(4096) {
                active(cancel)?;
            }
            carry = p.advance(carry, p.byte(i));
            p.prefix[i] = carry;
        }
        Ok(p)
    }

    #[inline]
    fn byte(&self, at: usize) -> u8 {
        if self.reverse {
            self.bytes[self.bytes.len() - 1 - at]
        } else {
            self.bytes[at]
        }
    }
    #[inline]
    fn advance(&self, mut n: usize, byte: u8) -> usize {
        while n > 0 && self.byte(n) != byte {
            n = self.prefix[n - 1];
        }
        if self.byte(n) == byte {
            n += 1;
        }
        n
    }

    fn scan(
        &self,
        rope: &Rope,
        r: Range<u64>,
        cancel: &AtomicBool,
        mut accept: impl FnMut(Range<u64>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let len = self.bytes.len() as u64;
        if r.end - r.start < len {
            return active(cancel);
        }
        let mut pos = if self.reverse { r.end } else { r.start };
        let mut carry = 0;
        let mut feed = |b| {
            carry = self.advance(carry, b);
            if self.reverse {
                pos -= 1;
            } else {
                pos += 1;
            }
            if carry as u64 == len {
                let hit = if self.reverse {
                    pos..pos + len
                } else {
                    pos - len..pos
                };
                carry = 0; // Always consume each non-overlapping occurrence once.
                match accept(hit) {
                    Ok(true) => {}
                    Ok(false) => return ControlFlow::Break(Ok(())),
                    Err(e) => return ControlFlow::Break(Err(e)),
                }
            }
            ControlFlow::Continue(())
        };
        let flow = rope.visit_bytes(r, self.reverse, &mut |chunk| {
            if let Err(e) = active(cancel) {
                return ControlFlow::Break(Err(e));
            }
            if self.reverse {
                for &b in chunk.iter().rev() {
                    feed(b)?;
                }
            } else {
                for &b in chunk {
                    feed(b)?;
                }
            }
            ControlFlow::Continue(())
        });
        if let ControlFlow::Break(v) = flow {
            v?;
        }
        active(cancel)
    }
}
impl Document {
    /// Find a match from the same left-to-right, non-overlapping set used
    /// by counting and Replace All. Forward requires match start >= from;
    /// backward requires match end <= from. Wrapping can return a match that
    /// straddles from. No case folding or Unicode normalization is done;
    /// physical CR and CRLF already appear as LF.
    pub fn find_literal(
        &self,
        needle: &str,
        from: u64,
        direction: SearchDirection,
        wrap: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<Range<u64>>, Error> {
        self.validate(&(from..from))?;
        let mut p = Pattern::new(needle, direction, cancel)?;
        let len = self.len_bytes();
        let rope = &self.current.rope;

        // A proper prefix which is also a suffix allows overlapping
        // occurrences, e.g. aba in ababa. Only in this case must we stream
        // from the original start to establish the canonical match set.
        if p.prefix.last().is_some_and(|&n| n != 0) {
            if p.reverse {
                p = Pattern::new(needle, SearchDirection::Forward, cancel)?;
                let mut last = None;
                p.scan(rope, 0..from, cancel, |hit| {
                    last = Some(hit);
                    Ok(true)
                })?;
                if last.is_none() && wrap && from < len {
                    p.scan(rope, 0..len, cancel, |hit| {
                        last = Some(hit);
                        Ok(true)
                    })?;
                }
                return Ok(last);
            }
            let mut first = None;
            let mut found = None;
            p.scan(rope, 0..len, cancel, |hit| {
                if hit.start >= from {
                    found = Some(hit);
                    Ok(false)
                } else {
                    if wrap && first.is_none() {
                        first = Some(hit);
                    }
                    Ok(true)
                }
            })?;
            return Ok(found.or(first));
        }

        // Without any proper prefix/suffix border the pattern cannot overlap
        // itself. Seek directly to the given boundary in either direction.
        let scan = |r| {
            let mut first = None;
            p.scan(rope, r, cancel, |hit| {
                first = Some(hit);
                Ok(false)
            })?;
            Ok::<_, Error>(first)
        };
        let first = scan(if p.reverse { 0..from } else { from..len })?;
        if first.is_some() || !wrap {
            return Ok(first);
        }
        let extra = (needle.len() - 1) as u64;
        if p.reverse && from < len {
            scan(from.saturating_sub(extra)..len)
        } else if !p.reverse && from > 0 {
            scan(0..from.saturating_add(extra).min(len))
        } else {
            Ok(None)
        }
    }

    fn all_literal(
        &self,
        needle: &str,
        cancel: &AtomicBool,
        mut f: impl FnMut(Range<u64>),
    ) -> Result<MatchSummary, Error> {
        let p = Pattern::new(needle, SearchDirection::Forward, cancel)?;
        let mut found = MatchSummary {
            count: 0,
            first: None,
        };
        p.scan(&self.current.rope, 0..self.len_bytes(), cancel, |hit| {
            if found.count == MAX_LITERAL_MATCHES {
                return Err(Error::Limit("превышен лимит совпадений: 32 768"));
            }
            found.count += 1;
            if found.first.is_none() {
                found.first = Some(hit.clone());
            }
            f(hit);
            Ok(true)
        })?;
        Ok(found)
    }

    /// Count all exact non-overlapping matches without allocating result rows.
    /// A count beyond the cap is an explicit error, not a misleading total.
    pub fn count_literal(&self, needle: &str, cancel: &AtomicBool) -> Result<MatchSummary, Error> {
        self.all_literal(needle, cancel, |_| {})
    }

    /// Prepare a whole-buffer replacement as an immutable transaction.
    /// Matching only uses original bytes, never bytes inserted by replacement.
    pub fn prepare_replace_all_literal(
        &self,
        needle: &str,
        replacement: &str,
        cancel: &AtomicBool,
    ) -> Result<ReplaceAllPlan, Error> {
        active(cancel)?;
        if replacement.len() > MAX_REPLACE_BYTES {
            return Err(Error::Limit("текст замены превышает 1 МиБ"));
        }
        let mut ranges = vec![];
        let identical = needle == replacement;
        let found = self.all_literal(needle, cancel, |r| {
            if !identical {
                ranges.push(r);
            }
        })?;
        let mut plan = ReplaceAllPlan {
            base: self.current.clone(),
            updated: None,
            weight: 0,
            report: ReplaceAll {
                matches: found.count,
                changed: false,
                caret: found.first.map(|r| r.end),
            },
        };
        if ranges.is_empty() {
            return Ok(plan);
        }
        self.current.encoding.check(replacement)?;
        let (add, _) = Rope::parse(replacement, Some(self.current.eol));
        let encoding = self.current.encoding;
        let bom = self.current.bom;
        let (rope, caret) = self.current.rope.replace_ordered(&ranges, &add, |r| {
            active(cancel)?;
            check_size(r.external_len(encoding, bom))
        })?;
        plan.weight = ((needle.len() as u64 + add.len() + 8192) * found.count as u64)
            .min(self.len_bytes() + rope.len() + 8192);
        plan.updated = Some(Revision {
            rope,
            ..(*self.current).clone()
        });
        plan.report.changed = true;
        plan.report.caret = caret;
        active(cancel)?;
        Ok(plan)
    }

    /// Commit once, if the live document still has the same source revision.
    /// Metadata such as the path and latest saved baseline remains live.
    pub fn apply_replace_all(&mut self, plan: ReplaceAllPlan) -> Result<ReplaceAll, Error> {
        if !Arc::ptr_eq(&self.current, &plan.base) {
            return Err(Error::StaleEdit);
        }
        if let Some(rev) = plan.updated {
            self.commit(rev, plan.weight);
        }
        Ok(plan.report)
    }

    pub fn replace_all_literal(
        &mut self,
        needle: &str,
        replacement: &str,
        cancel: &AtomicBool,
    ) -> Result<ReplaceAll, Error> {
        let plan = self.prepare_replace_all_literal(needle, replacement, cancel)?;
        active(cancel)?;
        self.apply_replace_all(plan)
    }
}
