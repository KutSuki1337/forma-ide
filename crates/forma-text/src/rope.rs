//! Persistent AVL rope. Each leaf holds at most 4 KiB of normalized UTF-8
//! and the original physical terminator for each of its logical newlines.
//! Branch summaries support rank/select without scanning earlier lines.
//! Mutations copy the search paths and bounded split leaves, not the document.
use crate::{Encoding, Error, LineEnding};
use std::{io::Write, ops::Range, sync::Arc};

const LEAF_BYTES: usize = 4096;
type Link = Option<Arc<Node>>;

#[derive(Clone, Copy, Default, Debug)]
struct Counts {
    bytes: u64,
    chars: u64,
    breaks: u64,
    utf16: u64,
    crlf: u64,
}

impl std::ops::Add for Counts {
    type Output = Self;
    fn add(self, b: Self) -> Self {
        Self {
            bytes: self.bytes + b.bytes,
            chars: self.chars + b.chars,
            breaks: self.breaks + b.breaks,
            utf16: self.utf16 + b.utf16,
            crlf: self.crlf + b.crlf,
        }
    }
}

#[derive(Debug)]
enum Kind {
    Leaf(Box<str>, Box<[LineEnding]>),
    Branch(Arc<Node>, Arc<Node>),
}

#[derive(Debug)]
struct Node {
    count: Counts,
    height: u8,
    kind: Kind,
}

impl Node {
    fn leaf(text: &str, eols: &[LineEnding]) -> Arc<Self> {
        debug_assert!(!text.is_empty() && text.len() <= LEAF_BYTES);
        debug_assert_eq!(text.bytes().filter(|b| *b == b'\n').count(), eols.len());
        Arc::new(Self {
            count: Counts {
                bytes: text.len() as u64,
                chars: text.chars().count() as u64,
                breaks: eols.len() as u64,
                utf16: text.encode_utf16().count() as u64,
                crlf: eols.iter().filter(|&&e| e == LineEnding::Crlf).count() as u64,
            },
            height: 1,
            kind: Kind::Leaf(text.into(), eols.into()),
        })
    }

    fn branch(a: Arc<Self>, b: Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            count: a.count + b.count,
            height: 1 + a.height.max(b.height),
            kind: Kind::Branch(a, b),
        })
    }

    fn children(&self) -> (&Arc<Self>, &Arc<Self>) {
        match &self.kind {
            Kind::Branch(a, b) => (a, b),
            Kind::Leaf(..) => unreachable!("only a branch can be two levels taller"),
        }
    }

    fn balanced(a: Arc<Self>, b: Arc<Self>) -> Arc<Self> {
        if a.height > b.height + 1 {
            let (left, right) = a.children();
            if left.height >= right.height {
                return Self::branch(left.clone(), Self::branch(right.clone(), b));
            }
            let (mid_left, mid_right) = right.children();
            return Self::branch(
                Self::branch(left.clone(), mid_left.clone()),
                Self::branch(mid_right.clone(), b),
            );
        }
        if b.height > a.height + 1 {
            let (left, right) = b.children();
            if right.height >= left.height {
                return Self::branch(Self::branch(a, left.clone()), right.clone());
            }
            let (mid_left, mid_right) = left.children();
            return Self::branch(
                Self::branch(a, mid_left.clone()),
                Self::branch(mid_right.clone(), right.clone()),
            );
        }
        Self::branch(a, b)
    }

    fn join(a: Arc<Self>, b: Arc<Self>) -> Arc<Self> {
        if a.height > b.height + 1 {
            let (left, right) = a.children();
            return Self::balanced(left.clone(), Self::join(right.clone(), b));
        }
        if b.height > a.height + 1 {
            let (left, right) = b.children();
            return Self::balanced(Self::join(a, left.clone()), right.clone());
        }
        if a.count.bytes + b.count.bytes <= LEAF_BYTES as u64 {
            if let (Kind::Leaf(at, ae), Kind::Leaf(bt, be)) = (&a.kind, &b.kind) {
                let mut joined = String::with_capacity(at.len() + bt.len());
                joined.push_str(at);
                joined.push_str(bt);
                let mut endings = Vec::with_capacity(ae.len() + be.len());
                endings.extend_from_slice(ae);
                endings.extend_from_slice(be);
                return Self::leaf(&joined, &endings);
            }
        }
        Self::branch(a, b)
    }

    fn split(self: &Arc<Self>, at: u64) -> (Link, Link) {
        if at == 0 {
            return (None, Some(self.clone()));
        }
        if at == self.count.bytes {
            return (Some(self.clone()), None);
        }
        match &self.kind {
            Kind::Leaf(text, ends) => {
                let (l, r) = text.split_at(at as usize);
                let nl = l.bytes().filter(|&b| b == b'\n').count();
                (
                    Some(Self::leaf(l, &ends[..nl])),
                    Some(Self::leaf(r, &ends[nl..])),
                )
            }
            Kind::Branch(a, b) => match at.cmp(&a.count.bytes) {
                std::cmp::Ordering::Less => {
                    let (l, r) = a.split(at);
                    (l, concat(r, Some(b.clone())))
                }
                std::cmp::Ordering::Equal => (Some(a.clone()), Some(b.clone())),
                std::cmp::Ordering::Greater => {
                    let (l, r) = b.split(at - a.count.bytes);
                    (concat(Some(a.clone()), l), r)
                }
            },
        }
    }

    // (Unicode scalar count, newline count) of a well-formed UTF-8 prefix.
    fn rank(&self, at: u64) -> Option<(u64, u64)> {
        if at == self.count.bytes {
            return Some((self.count.chars, self.count.breaks));
        }
        match &self.kind {
            Kind::Leaf(text, _) => {
                let s = text.get(..usize::try_from(at).ok()?)?;
                Some((
                    s.chars().count() as u64,
                    s.bytes().filter(|&b| b == b'\n').count() as u64,
                ))
            }
            Kind::Branch(a, b) => {
                if at < a.count.bytes {
                    a.rank(at)
                } else {
                    b.rank(at - a.count.bytes)
                        .map(|(chars, lines)| (chars + a.count.chars, lines + a.count.breaks))
                }
            }
        }
    }

    // UTF-8 offset of the zero-based scalar, or the end of the document.
    fn char_offset(&self, n: u64) -> Option<u64> {
        if n == self.count.chars {
            return Some(self.count.bytes);
        }
        match &self.kind {
            Kind::Leaf(text, _) => text
                .char_indices()
                .nth(usize::try_from(n).ok()?)
                .map(|(i, _)| i as u64),
            Kind::Branch(a, b) => {
                if n < a.count.chars {
                    a.char_offset(n)
                } else {
                    b.char_offset(n - a.count.chars).map(|i| i + a.count.bytes)
                }
            }
        }
    }

    fn break_offset(&self, n: u64) -> Option<u64> {
        if n >= self.count.breaks {
            return None;
        }
        match &self.kind {
            Kind::Leaf(text, _) => text
                .match_indices('\n')
                .nth(n as usize)
                .map(|(i, _)| i as u64),
            Kind::Branch(a, b) => {
                if n < a.count.breaks {
                    a.break_offset(n)
                } else {
                    b.break_offset(n - a.count.breaks)
                        .map(|i| i + a.count.bytes)
                }
            }
        }
    }

    fn visit_bytes<B>(
        &self,
        span: Range<u64>,
        reverse: bool,
        visit: &mut impl FnMut(&[u8]) -> std::ops::ControlFlow<B>,
    ) -> std::ops::ControlFlow<B> {
        use std::ops::ControlFlow;
        if span.is_empty() {
            return ControlFlow::Continue(());
        }
        match &self.kind {
            Kind::Leaf(text, _) => visit(&text.as_bytes()[span.start as usize..span.end as usize]),
            Kind::Branch(left, right) => {
                let split = left.count.bytes;
                let l = span.start.min(split)..span.end.min(split);
                let r = span.start.saturating_sub(split)..span.end.saturating_sub(split);
                if reverse {
                    right.visit_bytes(r, reverse, visit)?;
                    left.visit_bytes(l, reverse, visit)
                } else {
                    left.visit_bytes(l, reverse, visit)?;
                    right.visit_bytes(r, reverse, visit)
                }
            }
        }
    }

    fn append_range(&self, at: Range<u64>, to: &mut String) {
        if at.is_empty() {
            return;
        }
        match &self.kind {
            Kind::Leaf(text, _) => to.push_str(&text[at.start as usize..at.end as usize]),
            Kind::Branch(a, b) => {
                let cut = a.count.bytes;
                if at.start < cut {
                    a.append_range(at.start..at.end.min(cut), to);
                }
                if at.end > cut {
                    b.append_range(at.start.saturating_sub(cut)..at.end - cut, to);
                }
            }
        }
    }

    fn visit<E>(&self, f: &mut impl FnMut(&str, &[LineEnding]) -> Result<(), E>) -> Result<(), E> {
        match &self.kind {
            Kind::Leaf(s, e) => f(s, e),
            Kind::Branch(a, b) => {
                a.visit(f)?;
                b.visit(f)
            }
        }
    }
}

fn concat(a: Link, b: Link) -> Link {
    match (a, b) {
        (Some(a), Some(b)) => Some(Node::join(a, b)),
        (a, None) => a,
        (None, b) => b,
    }
}

// Two tokens may become a single physical CRLF when an edit removes the
// text between a lone CR and a lone LF. Retokenize only that new seam; the
// serialized bytes stay exact and the on-screen line count matches reopen.
fn physical_concat(a: Link, b: Link) -> Link {
    fn edge(node: &Node, first: bool) -> Option<LineEnding> {
        match &node.kind {
            Kind::Leaf(text, ends) if first && text.starts_with('\n') => ends.first().copied(),
            Kind::Leaf(text, ends) if !first && text.ends_with('\n') => ends.last().copied(),
            Kind::Leaf(..) => None,
            Kind::Branch(l, r) => edge(if first { l } else { r }, first),
        }
    }
    if let (Some(left), Some(right)) = (&a, &b) {
        if edge(left, false) == Some(LineEnding::Cr) && edge(right, true) == Some(LineEnding::Lf) {
            let prefix = left.split(left.count.bytes - 1).0;
            let suffix = right.split(1).1;
            return concat(
                concat(prefix, Some(Node::leaf("\n", &[LineEnding::Crlf]))),
                suffix,
            );
        }
    }
    concat(a, b)
}

fn assemble(leaves: &[Arc<Node>]) -> Link {
    match leaves.len() {
        0 => None,
        1 => Some(leaves[0].clone()),
        n => {
            let (l, r) = leaves.split_at(n / 2);
            Some(Node::branch(assemble(l).unwrap(), assemble(r).unwrap()))
        }
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Rope(Link);

impl Rope {
    /// `plain_lf` is None for loading existing bytes; otherwise pasted LF
    /// adopts the document's preferred EOL. Explicit CR and CRLF stay literal.
    pub fn parse(raw: &str, plain_lf: Option<LineEnding>) -> (Self, LineEnding) {
        let mut leaves = Vec::new();
        let mut buf = String::new();
        let mut ends = Vec::new();
        let mut hist = [0u64; 3];
        let mut first = [u64::MAX; 3];
        let mut iter = raw.chars().peekable();
        while let Some(ch) = iter.next() {
            let eol = match ch {
                '\r' if iter.next_if_eq(&'\n').is_some() => Some(LineEnding::Crlf),
                '\r' => Some(LineEnding::Cr),
                '\n' => Some(plain_lf.unwrap_or(LineEnding::Lf)),
                _ => None,
            };
            let ch = if eol.is_some() { '\n' } else { ch };
            if buf.len() + ch.len_utf8() > LEAF_BYTES {
                leaves.push(Node::leaf(&buf, &ends));
                buf.clear();
                ends.clear();
            }
            if let Some(e) = eol {
                let idx = e as usize;
                if hist[idx] == 0 {
                    first[idx] = hist.iter().sum();
                }
                hist[idx] += 1;
                ends.push(e);
            }
            buf.push(ch);
        }
        if !buf.is_empty() {
            leaves.push(Node::leaf(&buf, &ends));
        }
        let preferred = [LineEnding::Lf, LineEnding::Crlf, LineEnding::Cr]
            .into_iter()
            .min_by_key(|e| (std::cmp::Reverse(hist[*e as usize]), first[*e as usize]))
            .unwrap();
        (Self(assemble(&leaves)), preferred)
    }

    fn counts(&self) -> Counts {
        self.0.as_ref().map_or_else(Counts::default, |n| n.count)
    }

    pub fn len(&self) -> u64 {
        self.counts().bytes
    }

    pub fn rows(&self) -> u64 {
        self.counts().breaks + 1
    }

    pub fn external_len(&self, encoding: Encoding, bom: bool) -> u64 {
        let c = self.counts();
        (if bom { encoding.bom().len() as u64 } else { 0 })
            + match encoding {
                Encoding::Utf8 => c.bytes + c.crlf,
                Encoding::Utf16Le | Encoding::Utf16Be => 2 * (c.utf16 + c.crlf),
                Encoding::Windows1251 | Encoding::Windows1252 => c.chars + c.crlf,
            }
    }

    pub fn write(&self, encoding: Encoding, bom: bool, out: &mut impl Write) -> Result<(), Error> {
        if bom {
            out.write_all(encoding.bom())?;
        }
        if let Some(n) = &self.0 {
            // Assemble at most one physical leaf. A million short lines do
            // not result in two codec calls or file writes per line.
            let mut raw = String::new();
            n.visit(&mut |s, eols| {
                if eols.iter().all(|e| *e == LineEnding::Lf) {
                    return encoding.write(s, out);
                }
                raw.clear();
                let mut from = 0;
                for ((i, _), eol) in s.match_indices('\n').zip(eols) {
                    raw.push_str(&s[from..i]);
                    raw.push_str(eol.as_str());
                    from = i + 1;
                }
                raw.push_str(&s[from..]);
                encoding.write(&raw, out)
            })?;
        }
        Ok(())
    }

    pub fn check_encoding(&self, encoding: Encoding) -> Result<(), Error> {
        if let Some(n) = &self.0 {
            n.visit(&mut |s, _| encoding.check(s))?;
        }
        Ok(())
    }

    fn rank(&self, at: u64) -> Option<(u64, u64)> {
        match &self.0 {
            Some(n) => n.rank(at),
            None if at == 0 => Some((0, 0)),
            None => None,
        }
    }

    pub fn boundary(&self, at: u64) -> bool {
        self.rank(at).is_some()
    }

    fn char_offset(&self, n: u64) -> Option<u64> {
        match &self.0 {
            Some(r) => r.char_offset(n),
            None if n == 0 => Some(0),
            None => None,
        }
    }

    pub fn replace(&self, at: Range<u64>, with: &Self) -> Self {
        let Some(n) = &self.0 else {
            return with.clone();
        };
        let (left, rest) = n.split(at.start);
        let right = rest.and_then(|n| n.split(at.end - at.start).1);
        Self(physical_concat(
            physical_concat(left, with.0.clone()),
            right,
        ))
    }

    pub(crate) fn visit_bytes<B>(
        &self,
        span: Range<u64>,
        reverse: bool,
        visit: &mut impl FnMut(&[u8]) -> std::ops::ControlFlow<B>,
    ) -> std::ops::ControlFlow<B> {
        self.0
            .as_ref()
            .map_or(std::ops::ControlFlow::Continue(()), |n| {
                n.visit_bytes(span, reverse, visit)
            })
    }

    /// Reuse one physical-splicing algorithm for search and arbitrary edit
    /// transactions. Inputs are sorted, non-overlapping original coordinates.
    pub(crate) fn splice_ordered<'a>(
        &self,
        edits: impl IntoIterator<Item = (Range<u64>, &'a Self)>,
        mut prefix: impl FnMut(&Self) -> Result<(), Error>,
    ) -> Result<Self, Error> {
        let split = |node: Link, at| match node {
            Some(n) => n.split(at),
            None => (None, None),
        };
        let mut original = self.0.clone();
        let mut result = Self::default();
        let mut consumed = 0;
        for (span, with) in edits {
            let (gap, tail) = split(original, span.start - consumed);
            let (_, rest) = split(tail, span.end - span.start);
            result.0 = physical_concat(physical_concat(result.0, gap), with.0.clone());
            consumed = span.end;
            original = rest;
            // Another append can retag the last LF, but keeps its logical
            // position. This prefix's end is a stable post-edit caret.
            prefix(&result)?;
        }
        result.0 = physical_concat(result.0, original);
        Ok(result)
    }

    /// Splice matches from the original immutable coordinate space. Do not
    /// apply individual edits in reverse: merging a CR left of an edit with
    /// an LF right of it may shift an earlier match.
    pub(crate) fn replace_ordered(
        &self,
        ranges: &[Range<u64>],
        with: &Self,
        mut check: impl FnMut(&Self) -> Result<(), Error>,
    ) -> Result<(Self, Option<u64>), Error> {
        let mut first_caret = None;
        let result = self.splice_ordered(ranges.iter().cloned().map(|r| (r, with)), |r| {
            check(r)?;
            first_caret.get_or_insert_with(|| r.len());
            Ok(())
        })?;
        check(&result)?;
        Ok((result, first_caret))
    }

    /// Compare a validated span to another rope, including its physical
    /// newline styles. Only the bounded replacement is materialized.
    pub(crate) fn same_layout(&self, at: Range<u64>, other: &Self) -> Result<bool, Error> {
        if at.end - at.start != other.len() {
            return Ok(false);
        }
        if at.is_empty() {
            return Ok(true);
        }
        let piece = Self(
            self.0
                .as_ref()
                .and_then(|n| n.split(at.start).1)
                .and_then(|n| n.split(at.end - at.start).0),
        );
        let encoding = Encoding::Utf8;
        let len = other.external_len(encoding, false);
        if piece.external_len(encoding, false) != len {
            return Ok(false);
        }
        let mut raw = Vec::with_capacity(len as usize);
        other.write(encoding, false, &mut raw)?;
        struct Compare<'a> {
            left: &'a [u8],
            same: bool,
        }
        impl Write for Compare<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if self.same {
                    if let Some(left) = self.left.strip_prefix(data) {
                        self.left = left;
                    } else {
                        self.same = false;
                    }
                }
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut comparison = Compare {
            left: &raw,
            same: true,
        };
        piece.write(encoding, false, &mut comparison)?;
        Ok(comparison.same && comparison.left.is_empty())
    }

    // Caller has already validated range and UTF-8 boundaries.
    pub fn range_text(&self, at: Range<u64>) -> String {
        let mut output = String::with_capacity((at.end - at.start) as usize);
        if let Some(n) = &self.0 {
            n.append_range(at, &mut output);
        }
        output
    }

    pub fn line_start(&self, row: u64) -> Option<u64> {
        if row == 0 {
            Some(0)
        } else {
            self.0.as_ref()?.break_offset(row - 1).map(|i| i + 1)
        }
    }

    pub fn row_range(&self, row: u64) -> Option<Range<u64>> {
        let from = self.line_start(row)?;
        let to = self
            .0
            .as_ref()
            .and_then(|n| n.break_offset(row))
            .unwrap_or_else(|| self.len());
        Some(from..to)
    }

    pub fn offset_at(&self, row: u64, col: u64) -> Option<u64> {
        let range = self.row_range(row)?;
        let cols = self.rank(range.start)?.0..self.rank(range.end)?.0;
        self.char_offset(cols.start.saturating_add(col).min(cols.end))
    }

    pub fn position(&self, at: u64) -> Option<(u64, u64)> {
        let (chars, row) = self.rank(at)?;
        let first = self.line_start(row)?;
        Some((row, chars - self.rank(first)?.0))
    }

    pub fn previous(&self, at: u64) -> Option<u64> {
        self.char_offset(self.rank(at)?.0.checked_sub(1)?)
    }

    pub fn next(&self, at: u64) -> Option<u64> {
        self.char_offset(self.rank(at)?.0.checked_add(1)?)
    }

    #[cfg(test)]
    pub(crate) fn assert_invariants(&self) {
        fn walk(n: &Node) {
            match &n.kind {
                Kind::Leaf(t, e) => {
                    assert!(t.len() <= LEAF_BYTES && !t.is_empty());
                    assert_eq!(n.count.bytes, t.len() as u64);
                    assert_eq!(n.count.breaks, e.len() as u64);
                    assert_eq!(e.len(), t.matches('\n').count());
                    assert_eq!(n.height, 1);
                }
                Kind::Branch(a, b) => {
                    assert!(a.height.abs_diff(b.height) <= 1);
                    assert_eq!(n.height, 1 + a.height.max(b.height));
                    assert_eq!(n.count.bytes, a.count.bytes + b.count.bytes);
                    assert_eq!(n.count.breaks, a.count.breaks + b.count.breaks);
                    walk(a);
                    walk(b);
                }
            }
        }
        if let Some(root) = &self.0 {
            walk(root);
        }
    }
}
