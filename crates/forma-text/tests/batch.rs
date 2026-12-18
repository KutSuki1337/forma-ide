use forma_text::{
    BatchConflict, Document, Encoding, Error, LineEnding, TextEdit, MAX_BATCH_BYTES,
    MAX_BATCH_EDITS, MAX_BATCH_TEXT_BYTES, MAX_DOCUMENT_BYTES,
};
use std::{
    fs, io,
    ops::Range,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
static RUN: AtomicBool = AtomicBool::new(false);

fn edit(start: u64, end: u64, text: impl Into<String>) -> TextEdit {
    TextEdit {
        range: start..end,
        text: text.into(),
    }
}
fn utf16(raw: &str, little: bool) -> Vec<u8> {
    let mut result = if little {
        vec![0xff, 0xfe]
    } else {
        vec![0xfe, 0xff]
    };
    for w in raw.encode_utf16() {
        result.extend(if little {
            w.to_le_bytes()
        } else {
            w.to_be_bytes()
        });
    }
    result
}
fn normal(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

#[test]
fn unsorted_unicode_carets_and_selections_deduplicate_and_undo_as_one_snapshot() {
    let source = "A中🧵é\nβ end";
    let mut doc = Document::from_bytes(source.as_bytes()).unwrap();
    // An earlier independent operation must survive undo of the batch.
    doc.insert(17, "!").unwrap();
    let work = [
        edit(18, 18, "Z"),
        edit(1, 1, "🍀"),
        edit(4, 10, "OK"),
        edit(1, 1, "🍀"),
        edit(11, 13, "γ"),
        edit(4, 10, "OK"),
    ];
    let got = doc.edit_batch(&work, &RUN).unwrap();
    assert!(got.changed);
    assert_eq!(doc.text(), "A🍀中OK\nγ end!Z");
    assert_eq!(got.carets, [19, 5, 10, 5, 13, 10]);
    assert_eq!(got.unique_carets, [5, 10, 13, 19]);
    assert!(got.carets.iter().all(|&b| doc.position(b).is_some()));
    assert!(doc.undo());
    assert_eq!(doc.text(), "A中🧵é\nβ end!");
    assert!(doc.can_undo());
    assert!(doc.redo());
    assert_eq!(doc.text(), "A🍀中OK\nγ end!Z");
    assert!(doc.undo());
    assert!(doc.undo());
    assert_eq!(doc.text(), source);
    assert!(!doc.can_undo());
}

#[test]
fn overlapping_and_ambiguous_intents_refuse_all_edits_preserving_live_redo() {
    let mut doc = Document::from_bytes(b"0123456789").unwrap();
    doc.insert(10, "X").unwrap();
    assert!(doc.undo());
    let decisions = [
        (
            edit(3, 3, "x"),
            edit(3, 3, "y"),
            BatchConflict::DifferentText,
        ),
        (
            edit(3, 5, "x"),
            edit(3, 5, "y"),
            BatchConflict::DifferentText,
        ),
        (edit(2, 7, "x"), edit(4, 9, "y"), BatchConflict::Overlap),
        (edit(2, 7, "x"), edit(4, 4, "y"), BatchConflict::Overlap),
        (edit(2, 7, "x"), edit(2, 2, "y"), BatchConflict::Boundary),
        (edit(2, 7, "x"), edit(7, 7, "y"), BatchConflict::Boundary),
        (edit(2, 7, "x"), edit(7, 7, ""), BatchConflict::Boundary),
    ];
    for (a, b, reason) in decisions {
        let out = doc.edit_batch(&[edit(0, 0, "safe"), b, a], &RUN);
        assert!(
            matches!(out,Err(Error::ConflictingBatchEdits{first,second,reason:got}) if [first,second].contains(&1)&&[first,second].contains(&2)&&got==reason)
        );
        assert_eq!(doc.to_bytes().unwrap(), b"0123456789");
        assert!(!doc.can_undo() && doc.can_redo() && !doc.is_dirty());
    }
    assert!(doc.redo());
    assert_eq!(doc.to_bytes().unwrap(), b"0123456789X");
    let mut unicode = Document::from_bytes("abc中🙂def".as_bytes()).unwrap();
    for invalid in [
        edit(4, 4, "#"),
        edit(8, 10, "#"),
        edit(21, 21, "#"),
        edit(12, 2, "#"),
    ] {
        assert!(matches!(
            unicode.edit_batch(&[edit(0, 0, "ok"), invalid], &RUN),
            Err(Error::InvalidRange { .. })
        ));
        assert_eq!(unicode.text(), "abc中🙂def");
        assert!(!unicode.can_undo());
    }
}

#[test]
fn adjacent_selections_are_legal_and_joined_carets_are_distinct_only_once() {
    let mut doc = Document::from_bytes(b"0123456789").unwrap();
    let out = doc
        .edit_batch(&[edit(4, 6, ""), edit(2, 4, ""), edit(8, 9, "Q")], &RUN)
        .unwrap();
    assert_eq!(out.carets, [2, 2, 5]);
    assert_eq!(out.unique_carets, [2, 5]);
    assert_eq!(doc.to_bytes().unwrap(), b"0167Q9");
    assert!(doc.undo());
    assert_eq!(doc.to_bytes().unwrap(), b"0123456789");
    assert!(!doc.can_undo());
}

#[test]
fn utf16_mixed_eols_and_newly_joined_crlf_do_not_shift_other_original_edits() {
    let original = "A\rX\nB\r\nP\r\nC\rY\r\nZ";
    let expected = "A\r\nB\r\nP\r\nC\r前\r\n后\r끝\r\nZ";
    for little in [true, false] {
        let bytes = utf16(original, little);
        let mut doc = Document::from_bytes(&bytes).unwrap();
        assert_eq!(doc.preferred_eol(), LineEnding::Crlf);
        let source = doc.text();
        let x = source.find('X').unwrap() as u64;
        let y = source.find('Y').unwrap() as u64;
        let out = doc
            .edit_batch(
                &[
                    edit(y, y + 1, "前\n后\r끝"),
                    edit(x, x + 1, ""),
                    edit(y, y + 1, "前\n后\r끝"),
                ],
                &RUN,
            )
            .unwrap();
        let after = normal("A\r\nB\r\nP\r\nC\r前\r\n后\r끝").len() as u64;
        assert_eq!(out.carets, [after, 2, after]);
        assert_eq!(out.unique_carets, [2, after]);
        assert_eq!(doc.to_bytes().unwrap(), utf16(expected, little));
        assert_eq!(doc.text(), normal(expected));
        assert!(doc.undo());
        assert_eq!(doc.to_bytes().unwrap(), bytes);
        assert!(doc.redo());
        assert_eq!(doc.to_bytes().unwrap(), utf16(expected, little));
    }
}

#[test]
fn no_effect_batches_preserve_redo_and_physical_eol_changes_are_real_edits() {
    let mut doc = Document::from_bytes(b"\xef\xbb\xbfA\r\nB\r\nC\n").unwrap();
    doc.insert(doc.len_bytes(), "!").unwrap();
    assert!(doc.undo());
    let empty = doc.edit_batch(&[], &RUN).unwrap();
    assert!(!empty.changed && empty.carets.is_empty());
    let out = doc
        .edit_batch(&[edit(6, 6, ""), edit(0, 2, "A\n"), edit(6, 6, "")], &RUN)
        .unwrap();
    assert!(!out.changed);
    assert_eq!(out.carets, [6, 2, 6]);
    assert_eq!(out.unique_carets, [2, 6]);
    assert!(!doc.can_undo() && doc.can_redo() && !doc.is_dirty());
    let changed = doc.edit_batch(&[edit(0, 2, "A\r")], &RUN).unwrap();
    assert!(changed.changed);
    assert_eq!(doc.text(), "A\nB\nC\n");
    assert_eq!(doc.to_bytes().unwrap(), b"\xef\xbb\xbfA\rB\r\nC\n");
    assert!(doc.undo());
    assert_eq!(doc.to_bytes().unwrap(), b"\xef\xbb\xbfA\r\nB\r\nC\n");
}

#[test]
fn invalid_encodings_cancellation_count_and_payload_caps_do_not_partly_edit() {
    let mut doc =
        Document::from_bytes_with_encoding(&[0xc0, b' ', 0xc1], Encoding::Windows1251).unwrap();
    let original = doc.to_bytes().unwrap();
    let bytes = doc.len_bytes();
    let too_many = vec![edit(0, 0, ""); MAX_BATCH_EDITS + 1];
    let oversized = [
        edit(0, 0, "x"),
        edit(bytes, bytes, "y".repeat(MAX_BATCH_TEXT_BYTES + 1)),
    ];
    let large = "y".repeat(MAX_BATCH_TEXT_BYTES);
    let aggregate = vec![edit(0, 0, &large); MAX_BATCH_BYTES / MAX_BATCH_TEXT_BYTES + 1];
    assert!(matches!(
        doc.edit_batch(&too_many, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        doc.edit_batch(&oversized, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        doc.edit_batch(&aggregate, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        doc.edit_batch(&[edit(0, 0, "good"), edit(bytes, bytes, "🙂")], &RUN),
        Err(Error::Unrepresentable { .. })
    ));
    assert!(matches!(
        doc.edit_batch(&[edit(0, 0, "good")], &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert_eq!(doc.to_bytes().unwrap(), original);
    assert!(!doc.can_undo() && !doc.is_dirty());
}

#[test]
fn complete_blob_size_limit_has_no_partial_commit() {
    let data = vec![b'a'; (MAX_DOCUMENT_BYTES - 4) as usize];
    let mut doc = Document::from_bytes(&data).unwrap();
    let n = doc.len_bytes();
    assert!(matches!(
        doc.edit_batch(&[edit(0, 0, "abc"), edit(n, n, "xyz")], &RUN),
        Err(Error::TooLarge { .. })
    ));
    assert_eq!(doc.len_bytes(), n);
    assert!(!doc.can_undo() && !doc.is_dirty());
    assert_eq!(doc.slice(0..16).unwrap(), "a".repeat(16));
    assert_eq!(doc.slice(n - 16..n).unwrap(), "a".repeat(16));
}

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "forma-batch-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("test directory: {e}"),
            }
        }
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn prepared_batch_is_stale_on_same_length_edit_but_preserves_new_save_as_baseline() {
    let t = Tmp::new();
    let path = t.0.join("original.txt");
    let dest = t.0.join("second.txt");
    fs::write(&path, "x\r\n尾\n").unwrap();
    let mut doc = Document::open(&path).unwrap();
    let fixed = [edit(0, 1, "A"), edit(2, 5, "界")];
    let prepared = doc.clone().prepare_edit_batch(&fixed, &RUN).unwrap();
    assert!(prepared.report().changed);
    assert_eq!(fs::read(&path).unwrap(), "x\r\n尾\n".as_bytes());
    doc.replace(0..1, "p").unwrap(); // same length, line count, and file path
    assert!(matches!(
        doc.apply_edit_batch(prepared),
        Err(Error::StaleEdit)
    ));
    let future = doc.clone().prepare_edit_batch(&fixed, &RUN).unwrap();
    doc.save_as(&dest).unwrap();
    let baseline = fs::read(&dest).unwrap();
    doc.apply_edit_batch(future).unwrap();
    assert_eq!(doc.text(), "A\n界\n");
    assert_eq!(doc.path(), Some(dest.canonicalize().unwrap().as_path()));
    assert_eq!(fs::read(&dest).unwrap(), baseline);
    assert_eq!(doc.saved_bytes().unwrap(), baseline);
    assert_eq!(fs::read(&path).unwrap(), "x\r\n尾\n".as_bytes());
    assert!(doc.undo());
    assert!(!doc.is_dirty());
    assert_eq!(doc.to_bytes().unwrap(), baseline);
}

fn raw_layout(s: &str) -> (String, Vec<(u64, usize)>) {
    let mut out = String::new();
    let mut offsets = vec![(0, 0)];
    let mut at = 0;
    while let Some(ch) = s[at..].chars().next() {
        let pair = s[at..].starts_with("\r\n");
        at += if pair { 2 } else { ch.len_utf8() };
        out.push(if ch == '\r' { '\n' } else { ch });
        offsets.push((out.len() as u64, at));
    }
    (out, offsets)
}
fn physical_offset(src: &[(u64, usize)], needle: u64) -> usize {
    src[src
        .binary_search_by_key(&needle, |&(normalized_byte, _)| normalized_byte)
        .unwrap()]
    .1
}
fn oracle(raw: &str, layout: &[(u64, usize)], edits: &[TextEdit]) -> (String, Vec<u64>) {
    let mut by_index = (0..edits.len()).collect::<Vec<_>>();
    by_index.sort_unstable_by_key(|&i| (edits[i].range.start, edits[i].range.end, i));
    let mut raw_out = String::new();
    let mut caret = vec![0; edits.len()];
    let mut last: Option<(&Range<u64>, u64)> = None;
    let mut from = 0;
    for i in by_index {
        let r = &edits[i].range;
        if let Some((prev, pos)) = last {
            if prev == r {
                caret[i] = pos;
                continue;
            }
        }
        let a = physical_offset(layout, r.start);
        let b = physical_offset(layout, r.end);
        raw_out.push_str(&raw[from..a]);
        raw_out.push_str(&edits[i].text);
        caret[i] = normal(&raw_out).len() as u64;
        from = b;
        last = Some((r, caret[i]));
    }
    raw_out.push_str(&raw[from..]);
    (raw_out, caret)
}
#[test]
fn randomized_multicaret_transactions_match_independent_physical_projection_and_history() {
    const TOK: &[&str] = &[
        "a", "Z", "x", "\r", "\n", "\r\n", "🙂", "𝄞", "界", "e\u{301}",
    ];
    const REPL: &[&str] = &["", "A", "🧵", "Y\r\n", "\r", "界\r\n!", "é"];
    let mut seed = 0x5da2_d91a_6caa_8025_u64;
    let rand = |s: &mut u64| {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s as usize
    };
    for k in 0..192 {
        let raw = (0..92)
            .map(|_| TOK[rand(&mut seed) % TOK.len()])
            .collect::<String>();
        let (source, layout) = raw_layout(&raw);
        let mut edits = vec![];
        for i in (0..layout.len() - 3).step_by(4) {
            let len = rand(&mut seed) % 3;
            edits.push(edit(
                layout[i].0,
                layout[i + len].0,
                REPL[rand(&mut seed) % REPL.len()],
            ));
            if i % 12 == 0 {
                edits.push(edits.last().unwrap().clone());
            }
        }
        let turn = k % edits.len();
        edits.rotate_left(turn);
        edits.reverse();
        let (raw_out, carets) = oracle(&raw, &layout, &edits);
        let mut unique = carets.clone();
        unique.sort_unstable();
        unique.dedup();
        let mut doc = Document::from_bytes(raw.as_bytes()).unwrap();
        assert_eq!(doc.text(), source);
        let out = doc.edit_batch(&edits, &RUN).unwrap();
        assert_eq!(out.carets, carets);
        assert_eq!(out.unique_carets, unique);
        assert!(carets.iter().all(|&b| doc.position(b).is_some()));
        assert_eq!(doc.text(), normal(&raw_out));
        assert_eq!(doc.to_bytes().unwrap(), raw_out.as_bytes());
        if out.changed {
            assert!(doc.undo() && !doc.can_undo());
            assert_eq!(doc.to_bytes().unwrap(), raw.as_bytes());
            assert!(doc.redo());
            assert_eq!(doc.to_bytes().unwrap(), raw_out.as_bytes());
        }
    }
}

#[test]
fn across_rope_leaves_and_at_maximum_caret_count() {
    // Leaf one ends before the three-byte CJK scalar. The first span
    // includes the last ASCII byte before it and the subsequent emoji.
    let prefix = "A".repeat(4093);
    let far = "0123456789".repeat(820);
    let source = format!("{prefix}xy界🧵\n{far}尾");
    let mut doc = Document::from_bytes(source.as_bytes()).unwrap();
    let first = 4094;
    let end = first + "y界🧵".len() as u64;
    let last = source.find('尾').unwrap() as u64;
    let outcome = doc
        .edit_batch(&[edit(last, last, "!"), edit(first, end, "β")], &RUN)
        .unwrap();
    assert_eq!(doc.text(), format!("{prefix}xβ\n{far}!尾"));
    assert_eq!(
        outcome.carets,
        [
            last - ("y界🧵".len() as u64) + "β!".len() as u64,
            first + "β".len() as u64
        ]
    );
    assert!(doc.undo());
    assert_eq!(doc.text(), source);

    let input = "abc\n".repeat(MAX_BATCH_EDITS);
    let mut doc = Document::from_bytes(input.as_bytes()).unwrap();
    let requests = (0..MAX_BATCH_EDITS)
        .rev()
        .map(|i| edit((4 * i + 1) as u64, (4 * i + 2) as u64, "界"))
        .collect::<Vec<_>>();
    let report = doc.edit_batch(&requests, &RUN).unwrap();
    assert_eq!(doc.text(), "a界c\n".repeat(MAX_BATCH_EDITS));
    assert_eq!(report.carets[0], (6 * (MAX_BATCH_EDITS - 1) + 4) as u64);
    assert_eq!(report.carets[MAX_BATCH_EDITS - 1], 4);
    assert_eq!(report.unique_carets.len(), MAX_BATCH_EDITS);
    assert!(doc.undo() && !doc.can_undo());
    assert_eq!(doc.text(), input);
}
