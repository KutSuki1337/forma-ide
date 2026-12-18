use forma_text::{
    Document, Encoding, Error,
    SearchDirection::{Backward, Forward},
    MAX_LITERAL_BYTES, MAX_LITERAL_MATCHES, MAX_REPLACE_BYTES,
};
use std::{
    fs,
    ops::Range,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
static RUN: AtomicBool = AtomicBool::new(false);

#[test]
fn utf8_seams_long_queries_and_case_sensitive_literal_ranges() {
    // The first four target bytes fill the first 4 KiB rope leaf exactly.
    let long = format!("{}界🧵é\n", "z".repeat(9000));
    let src = format!("{}A界🧵é\n{long}a界🧵e\u{301}\nA界🧵é\n", "x".repeat(4092));
    let d = Document::from_bytes(src.as_bytes()).unwrap();
    let target = "A界🧵é\n";
    let at = 4092u64;
    let end = at + target.len() as u64;
    let last = src.rfind(target).unwrap() as u64;
    assert_eq!(
        d.find_literal(target, 0, Forward, false, &RUN).unwrap(),
        Some(at..end)
    );
    assert_eq!(
        d.find_literal(target, end, Forward, false, &RUN).unwrap(),
        Some(last..last + target.len() as u64)
    );
    assert_eq!(
        d.find_literal(target, last, Backward, false, &RUN).unwrap(),
        Some(at..end)
    );
    assert_eq!(
        d.find_literal(target, d.len_bytes(), Backward, false, &RUN)
            .unwrap(),
        Some(last..last + target.len() as u64)
    );
    let i = src.find(&long).unwrap() as u64;
    assert_eq!(
        d.find_literal(&long, d.len_bytes(), Backward, false, &RUN)
            .unwrap(),
        Some(i..i + long.len() as u64)
    );
    assert_eq!(d.count_literal(target, &RUN).unwrap().count, 2);
    assert_eq!(d.count_literal("a界🧵é", &RUN).unwrap().count, 0);
    assert_eq!(d.count_literal("e\u{301}", &RUN).unwrap().count, 1);
    assert!(matches!(
        d.find_literal(target, at + 2, Forward, false, &RUN),
        Err(Error::InvalidRange { .. })
    ));
}

#[test]
fn wrap_finds_the_only_match_even_when_it_straddles_the_cursor() {
    let source = "start ⟨éЖ🙂⟩ finish";
    let d = Document::from_bytes(source.as_bytes()).unwrap();
    let needle = "⟨éЖ🙂⟩";
    let start = source.find(needle).unwrap() as u64;
    let reverse_at = start + "⟨é".len() as u64;
    let r = start..start + needle.len() as u64;
    for dir in [Forward, Backward] {
        assert_eq!(
            d.find_literal(needle, reverse_at, dir, false, &RUN)
                .unwrap(),
            None
        );
        assert_eq!(
            d.find_literal(needle, reverse_at, dir, true, &RUN).unwrap(),
            Some(r.clone())
        );
    }
    assert_eq!(
        d.find_literal(needle, 0, Backward, true, &RUN).unwrap(),
        Some(r.clone())
    );
    assert_eq!(
        d.find_literal(needle, d.len_bytes(), Forward, true, &RUN)
            .unwrap(),
        Some(r)
    );
}

#[test]
fn counting_and_replace_all_do_not_reprocess_inserted_bytes_or_overlap() {
    let mut d = Document::from_bytes(b"aaaaa").unwrap();
    d.insert(5, "!").unwrap();
    let orig = d.to_bytes().unwrap();
    let n = d.count_literal("aa", &RUN).unwrap();
    assert_eq!((n.count, n.first), (2, Some(0..2)));
    let r = d.replace_all_literal("aa", "aaa", &RUN).unwrap();
    assert_eq!((r.matches, r.changed, r.caret), (2, true, Some(3)));
    assert_eq!(d.to_bytes().unwrap(), b"aaaaaaa!");
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), orig);
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), b"aaaaa");
    assert!(!d.can_undo());
    assert!(d.redo());
    assert!(d.redo());
    assert_eq!(d.to_bytes().unwrap(), b"aaaaaaa!");
}

#[test]
fn atomic_bulk_splice_preserves_mixed_eols_bom_and_existing_utf16_byte_order() {
    let disk = "lead\r\nα X\rX\n🧵 X\r\n尾\rSolo";
    let predicted = "lead\r\nα {Y}\r{Y}\n🧵 {Y}\r\n尾\rSolo";
    for e in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let wire = |s: &str| {
            let mut out = match e {
                Encoding::Utf8 => vec![0xef, 0xbb, 0xbf],
                Encoding::Utf16Le => vec![0xff, 0xfe],
                _ => vec![0xfe, 0xff],
            };
            if e == Encoding::Utf8 {
                out.extend_from_slice(s.as_bytes());
            } else {
                for word in s.encode_utf16() {
                    out.extend(if e == Encoding::Utf16Le {
                        word.to_le_bytes()
                    } else {
                        word.to_be_bytes()
                    });
                }
            }
            out
        };
        let original = wire(disk);
        let mut d = Document::from_bytes(&original).unwrap();
        assert_eq!(d.encoding(), e);
        assert!(d.has_bom());
        assert_eq!(d.count_literal("X\nX", &RUN).unwrap().count, 1);
        let first = d
            .find_literal("X", 0, Forward, false, &RUN)
            .unwrap()
            .unwrap()
            .start;
        let rep = d.replace_all_literal("X", "{Y}", &RUN).unwrap();
        assert_eq!((rep.matches, rep.caret), (3, Some(first + 3)));
        assert_eq!(d.to_bytes().unwrap(), wire(predicted));
        assert_eq!(d.line_count(), 6);
        assert!(d.undo());
        assert_eq!(d.to_bytes().unwrap(), original);
        assert!(!d.can_undo());
        assert!(d.redo());
        assert_eq!(d.to_bytes().unwrap(), wire(predicted));
    }
}

#[test]
fn removing_text_can_join_new_crlf_seams_without_moving_later_original_hits() {
    let raw = "M\rX\nN\r\nM\rX\nN\nM\rX";
    let mut d = Document::from_bytes(raw.as_bytes()).unwrap();
    let expected = raw.replace('X', "");
    let r = d.replace_all_literal("X", "", &RUN).unwrap();
    assert_eq!((r.matches, r.changed, r.caret), (3, true, Some(2)));
    assert_eq!(d.to_bytes().unwrap(), expected.as_bytes());
    assert_eq!(
        d.text(),
        Document::from_bytes(expected.as_bytes()).unwrap().text()
    );
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), raw.as_bytes());
    let mut adjacent = Document::from_bytes(b"before\rX\nX\r\nafter").unwrap();
    assert_eq!(
        adjacent
            .replace_all_literal("X\n", "", &RUN)
            .unwrap()
            .matches,
        2
    );
    assert_eq!(adjacent.to_bytes().unwrap(), b"before\rafter");
}

#[test]
fn newlines_in_replacement_use_the_current_eol_rule_and_explicit_cr_is_preserved() {
    let mut d = Document::from_bytes(b"X\r\nX\r\nleft\nlast").unwrap();
    let r = d.replace_all_literal("X", "a\nb\rc\r\nd", &RUN).unwrap();
    assert_eq!(r.matches, 2);
    assert_eq!(r.caret, Some(7));
    assert_eq!(
        d.to_bytes().unwrap(),
        b"a\r\nb\rc\r\nd\r\na\r\nb\rc\r\nd\r\nleft\nlast"
    );
}

#[test]
fn no_op_refusal_and_cancel_leave_current_revision_and_redo_intact() {
    let mut d =
        Document::from_bytes_with_encoding(&[0xc0, b' ', 0xc0], Encoding::Windows1251).unwrap();
    d.insert(d.len_bytes(), "!").unwrap();
    assert!(d.undo());
    let orig = d.to_bytes().unwrap();
    assert_eq!(d.replace_all_literal("А", "А", &RUN).unwrap().matches, 2);
    assert!(
        !d.replace_all_literal("missing", "🙂", &RUN)
            .unwrap()
            .changed
    );
    assert!(matches!(
        d.replace_all_literal("А", "🙂", &RUN),
        Err(Error::Unrepresentable { .. })
    ));
    for needle in ["", "\r\n"] {
        assert!(d.replace_all_literal(needle, "", &RUN).is_err());
    }
    let stopped = AtomicBool::new(true);
    assert!(matches!(
        d.replace_all_literal("А", "В", &stopped),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        d.find_literal("А", 0, Forward, false, &stopped),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        d.count_literal("А", &stopped),
        Err(Error::Cancelled)
    ));
    assert_eq!(d.to_bytes().unwrap(), orig);
    assert!(!d.is_dirty() && !d.can_undo() && d.can_redo());
    assert!(d.redo());
    assert_eq!(d.to_bytes().unwrap(), [0xc0, b' ', 0xc0, b'!']);
}

#[test]
fn query_match_and_encoded_output_caps_refuse_whole_transactions() {
    let mut d = Document::from_bytes(&vec![b'a'; MAX_LITERAL_MATCHES + 1]).unwrap();
    assert!(matches!(d.count_literal("a", &RUN), Err(Error::Limit(_))));
    assert!(matches!(
        d.replace_all_literal("a", "b", &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        d.find_literal(&"a".repeat(MAX_LITERAL_BYTES + 1), 0, Forward, false, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        d.replace_all_literal("a", &"b".repeat(MAX_REPLACE_BYTES + 1), &RUN),
        Err(Error::Limit(_))
    ));
    assert!(!d.can_undo() && !d.is_dirty());
    assert_eq!(d.to_bytes().unwrap(), vec![b'a'; MAX_LITERAL_MATCHES + 1]);
    let mut d = Document::from_bytes(&[b'a'; 36]).unwrap();
    let long = "y".repeat(MAX_REPLACE_BYTES);
    assert!(matches!(
        d.replace_all_literal("a", &long, &RUN),
        Err(Error::TooLarge { .. })
    ));
    assert!(!d.can_undo() && !d.is_dirty());
    assert_eq!(d.to_bytes().unwrap(), vec![b'a'; 36]);
}

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "forma-search-test-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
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
fn plan_can_commit_after_save_as_but_not_after_a_same_length_edit() {
    let tmp = Tmp::new();
    let path = tmp.0.join("example.txt");
    let dest = tmp.0.join("save-as.txt");
    fs::write(&path, "原 X\r\nnext X\n").unwrap();
    let mut d = Document::open(&path).unwrap();
    let future = d
        .clone()
        .prepare_replace_all_literal("X", "新", &RUN)
        .unwrap();
    assert_eq!(future.report().matches, 2);
    let at = d
        .find_literal("X", 0, Forward, false, &RUN)
        .unwrap()
        .unwrap();
    d.replace(at, "Y").unwrap();
    assert!(matches!(d.apply_replace_all(future), Err(Error::StaleEdit)));
    let advanced = d
        .clone()
        .prepare_replace_all_literal("X", "改", &RUN)
        .unwrap();
    d.save_as(&dest).unwrap();
    let baseline = fs::read(&dest).unwrap();
    let out = d.apply_replace_all(advanced).unwrap();
    assert_eq!(out.matches, 1);
    assert_eq!(d.path(), Some(dest.canonicalize().unwrap().as_path()));
    assert_eq!(d.saved_bytes().unwrap(), baseline);
    assert_eq!(fs::read(&dest).unwrap(), baseline);
    assert_eq!(fs::read(&path).unwrap(), "原 X\r\nnext X\n".as_bytes());
    assert!(d.is_dirty());
    assert!(d.undo() && !d.is_dirty());
    assert_eq!(d.to_bytes().unwrap(), baseline);
}

fn normalize_with_physical_boundaries(raw: &str) -> (String, Vec<Option<usize>>) {
    let mut normal = String::new();
    let mut boundaries = vec![Some(0)];
    let mut read = 0;
    while read < raw.len() {
        let text = &raw[read..];
        let (ch, n) = if text.starts_with("\r\n") {
            ('\n', 2)
        } else {
            let c = text.chars().next().unwrap();
            (if c == '\r' { '\n' } else { c }, c.len_utf8())
        };
        read += n;
        normal.push(ch);
        boundaries.resize(normal.len(), None);
        boundaries.push(Some(read));
    }
    (normal, boundaries)
}
fn literal_oracle(
    s: &str,
    n: &str,
    from: u64,
    dir: forma_text::SearchDirection,
    wrap: bool,
) -> Option<Range<u64>> {
    let found = s
        .match_indices(n)
        .map(|(i, m)| i as u64..(i + m.len()) as u64);
    let all = found.collect::<Vec<_>>();
    match dir {
        Forward => all
            .iter()
            .find(|r| r.start >= from)
            .or_else(|| if wrap { all.first() } else { None })
            .cloned(),
        Backward => all
            .iter()
            .rfind(|r| r.end <= from)
            .or_else(|| if wrap { all.last() } else { None })
            .cloned(),
    }
}

#[test]
fn randomized_forward_reverse_wrap_count_and_bulk_edits_match_independent_physical_oracle() {
    const ITEMS: &[&str] = &[
        "a", "b", "a", "A", "é", "e\u{301}", "🧵", "尾", "\n", "\r", "\r\n",
    ];
    const PATTERNS: &[&str] = &[
        "a", "aba", "A", "\n", "a\n", "\n\n", "尾a", "é", "e\u{301}", "🧵", "notfound",
    ];
    const REPL: &[&str] = &["", "a", "aba", "尾🧵", "\r", "\r\n", "Tail\r\nHead"];
    let mut seed = 0x009f_e0a8_801c_de83_u64;
    let random = |n: &mut u64| {
        *n ^= *n << 13;
        *n ^= *n >> 7;
        *n ^= *n << 17;
        *n as usize
    };
    for k in 0..192 {
        let raw = (0..60)
            .map(|_| ITEMS[random(&mut seed) % ITEMS.len()])
            .collect::<String>();
        let (norm, bounds) = normalize_with_physical_boundaries(&raw);
        let mut d = Document::from_bytes(raw.as_bytes()).unwrap();
        assert_eq!(d.text(), norm);
        let valid = bounds
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_some())
            .map(|(i, _)| i as u64)
            .collect::<Vec<_>>();
        let needle = PATTERNS[k % PATTERNS.len()];
        for _ in 0..7 {
            let start = valid[random(&mut seed) % valid.len()];
            for dir in [Forward, Backward] {
                for wrap in [false, true] {
                    assert_eq!(
                        d.find_literal(needle, start, dir, wrap, &RUN).unwrap(),
                        literal_oracle(&norm, needle, start, dir, wrap)
                    );
                }
            }
        }
        let repl = REPL[random(&mut seed) % REPL.len()];
        let originals = norm
            .match_indices(needle)
            .map(|(i, x)| i..i + x.len())
            .collect::<Vec<_>>();
        let count = d.count_literal(needle, &RUN).unwrap();
        assert_eq!(count.count, originals.len());
        assert_eq!(
            count.first,
            originals.first().map(|r| r.start as u64..r.end as u64)
        );
        let expect = if needle == repl {
            raw.clone()
        } else {
            // Independent raw-slice oracle: only matched normalized intervals
            // are replaced; the unselected physical CR/LF/CRLF are untouched.
            let mut s = String::new();
            let mut pos = 0;
            for r in &originals {
                let a = bounds[r.start].unwrap();
                let b = bounds[r.end].unwrap();
                s.push_str(&raw[pos..a]);
                s.push_str(repl); // test replacements use explicit CR/CRLF, not implicit LF
                pos = b;
            }
            s.push_str(&raw[pos..]);
            s
        };
        let res = d.replace_all_literal(needle, repl, &RUN).unwrap();
        assert_eq!(res.matches, originals.len());
        assert_eq!(d.to_bytes().unwrap(), expect.as_bytes());
        if let Some(at) = res.caret {
            assert!(d.position(at).is_some());
        }
        if res.changed {
            assert!(d.undo());
            assert_eq!(d.to_bytes().unwrap(), raw.as_bytes());
            assert!(d.redo());
            assert_eq!(d.to_bytes().unwrap(), expect.as_bytes());
        } else {
            assert!(!d.can_undo());
        }
    }
}

#[test]
fn forward_previous_count_and_replace_all_agree_on_overlapping_candidate_sets() {
    let source = "ababa ababa";
    let mut d = Document::from_bytes(source.as_bytes()).unwrap();
    assert_eq!(d.count_literal("aba", &RUN).unwrap().count, 2);
    assert_eq!(
        d.find_literal("aba", 1, Forward, false, &RUN).unwrap(),
        Some(6..9)
    );
    assert_eq!(
        d.find_literal("aba", d.len_bytes(), Backward, false, &RUN)
            .unwrap(),
        Some(6..9)
    );
    assert_eq!(
        d.find_literal("aba", 6, Backward, false, &RUN).unwrap(),
        Some(0..3)
    );
    assert_eq!(
        d.find_literal("aba", 1, Backward, true, &RUN).unwrap(),
        Some(6..9)
    );
    assert_eq!(
        d.find_literal("aba", 8, Forward, true, &RUN).unwrap(),
        Some(0..3)
    );
    assert_eq!(d.replace_all_literal("aba", "X", &RUN).unwrap().matches, 2);
    assert_eq!(d.text(), "Xba Xba");
}
