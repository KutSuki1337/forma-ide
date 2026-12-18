use forma_text::{
    Document, RegexError, RegexMatches, RegexOptions, RegexPattern, RegexSyntaxIssue,
    MAX_REGEX_MATCHES, MAX_REGEX_PATTERN_BYTES, MAX_REGEX_SNAPSHOT_BYTES,
};
use regex_automata::nfa::thompson::pikevm::PikeVM;
use std::{
    fs,
    ops::Range,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static RUN: AtomicBool = AtomicBool::new(false);

fn re(p: &str) -> RegexPattern {
    RegexPattern::compile(p, RegexOptions::default(), &RUN).unwrap()
}
fn search(doc: &Document, p: &str) -> RegexMatches {
    doc.find_regex(&re(p), MAX_REGEX_MATCHES, &RUN).unwrap()
}
fn ranges(doc: &Document, p: &str) -> Vec<Range<u64>> {
    let found = search(doc, p);
    assert!(!found.truncated());
    found.ranges().to_vec()
}
fn doc(s: &str) -> Document {
    Document::from_bytes(s.as_bytes()).unwrap()
}

#[test]
fn exact_leftmost_preference_and_nonoverlapping_matches() {
    let value = doc("ababa foo fooo x1yx2y");
    assert_eq!(ranges(&value, "aba"), vec![0..3]);
    assert_eq!(ranges(&value, "ab|aba"), [0..2, 2..4]);
    assert_eq!(ranges(&value, "aba|ab"), vec![0..3]);
    assert_eq!(ranges(&value, "foo|fooo"), [6..9, 10..13]);
    assert_eq!(ranges(&value, "fooo|foo"), [6..9, 10..14]);
    assert_eq!(ranges(&value, "x.*y"), vec![15..21]);
    assert_eq!(ranges(&value, "x.*?y"), [15..18, 18..21]);
    assert_eq!(ranges(&value, r"(?<number>\d)"), [16..17, 19..20]);
}

#[test]
fn normalized_whole_buffer_and_line_anchors_and_dot() {
    let value = doc("x\r\nα\r猫\n\nX");
    assert_eq!(value.text(), "x\nα\n猫\n\nX");
    assert_eq!(ranges(&value, "^.$"), []);
    assert_eq!(ranges(&value, "(?m)^.$"), [0..1, 2..4, 5..8, 10..11]);
    let multi = RegexPattern::compile(
        "^.$",
        RegexOptions {
            multi_line: true,
            ..RegexOptions::default()
        },
        &RUN,
    )
    .unwrap();
    assert_eq!(
        value.find_regex(&multi, 4, &RUN).unwrap().ranges(),
        &[0..1, 2..4, 5..8, 10..11]
    );
    assert_eq!(ranges(&value, r"\Ax.*X\z"), []);
    assert_eq!(ranges(&value, r"(?s)\Ax.*X\z"), vec![0..11]);
    assert_eq!(ranges(&value, r"\r"), []);
    assert_eq!(ranges(&value, r"(?m)^$"), vec![9..9]);
    assert_eq!(ranges(&doc("x\r\n"), "(?m)^$"), vec![2..2]);
}

#[test]
fn unicode_and_zero_width_only_at_scalar_boundaries() {
    let value = doc("é猫🙂");
    assert_eq!(ranges(&value, "(?:)"), [0..0, 2..2, 5..5, 9..9]);
    assert_eq!(ranges(&value, "é|(?:)"), [0..2, 5..5, 9..9]);
    assert_eq!(ranges(&value, "(?:)|é"), [0..0, 2..2, 5..5, 9..9]);
    assert_eq!(ranges(&value, ".*"), vec![0..9]);
    assert_eq!(ranges(&doc(""), "^$"), vec![0..0]);

    let value = doc("Σ σ ς\nПРИВЕТ привет PrIvEt\n猫 x猫 猫!\ne\u{301} é");
    let greek = search(&value, r"\p{Greek}");
    assert_eq!(greek.ranges(), &[0..2, 3..5, 6..8]);
    let fold = RegexPattern::compile(
        "привет",
        RegexOptions {
            case_insensitive: true,
            ..RegexOptions::default()
        },
        &RUN,
    )
    .unwrap();
    let hits = value.find_regex(&fold, 4, &RUN).unwrap();
    assert_eq!(hits.ranges(), &[9..21, 22..34]);
    assert_eq!(ranges(&value, r"(?i)Σ"), [0..2, 3..5, 6..8]);
    assert!(search(&value, r"(?i:Σ)(?-i:Σ)").ranges().is_empty());
    assert_eq!(search(&value, r"\b猫\b").ranges().len(), 2);
    assert_eq!(search(&value, r"\b\w+\b").ranges().len(), 11);
    let one = search(&value, "e\\p{M}");
    assert_eq!(one.ranges().len(), 1);
    assert_eq!(value.slice(one.ranges()[0].clone()).unwrap(), "e\u{301}");
    let one = search(&value, "é");
    assert_eq!(one.ranges().len(), 1);
    assert_eq!(value.slice(one.ranges()[0].clone()).unwrap(), "é");
}

#[test]
fn reaches_across_rope_leaf_and_uses_unsaved_revision() {
    let mut value = doc(&format!("{}foo\r\n猫🙂done", "β".repeat(2047)));
    let hit = search(&value, r"foo\n\p{Han}🙂");
    assert_eq!(hit.ranges(), std::slice::from_ref(&(4094..4105)));
    assert!(hit.is_current(&value));
    assert!(hit.is_current(&value.clone()));
    assert!(!hit.is_current(&doc(&value.text())));
    value.insert(4094, "! ").unwrap();
    assert!(!hit.is_current(&value));
    let edited = search(&value, r"foo\n\p{Han}🙂");
    assert_eq!(edited.ranges(), std::slice::from_ref(&(4096..4107)));
    assert!(value.undo());
    assert!(hit.is_current(&value));
    assert!(!edited.is_current(&value));
    // Running Find cannot add an undo step or discard redo.
    let _ = search(&value, ".+");
    assert!(value.redo());
    assert!(edited.is_current(&value));
    assert!(value.undo());
    assert!(!value.undo());
}

#[test]
fn compile_errors_are_structured_and_point_into_the_pattern() {
    for (pattern, issue, span) in [
        ("猫(?=a)", RegexSyntaxIssue::LookAround, 3..6),
        ("x(?!a)", RegexSyntaxIssue::LookAround, 1..4),
        ("(?<=猫)x", RegexSyntaxIssue::LookAround, 0..4),
        ("(?<!x)y", RegexSyntaxIssue::LookAround, 0..4),
        (r"(a)\1", RegexSyntaxIssue::Backreference, 3..5),
        (r"(?<a>x)\k<a>", RegexSyntaxIssue::Backreference, 7..9),
        (r"(?P<a>x)(?P=a)", RegexSyntaxIssue::Backreference, 8..12),
        (r"(a)\g{1}", RegexSyntaxIssue::Backreference, 3..5),
        (r"[abc", RegexSyntaxIssue::Invalid, 0..1),
        (r"(?-u:\xFF)", RegexSyntaxIssue::InvalidUtf8, 5..9),
    ] {
        let error = RegexPattern::compile(pattern, RegexOptions::default(), &RUN).unwrap_err();
        assert_eq!(
            error,
            RegexError::Syntax {
                issue,
                pattern_bytes: span
            },
            "{pattern}"
        );
    }
    let value = doc(r"(?=a) \1 (?P=a)");
    assert_eq!(ranges(&value, r"\(\?=a\) \\1 \(\?P=a\)"), vec![0..15]);
    assert_eq!(ranges(&value, "(?x)(?: # (?=x)\n\\(\\?=a\\))"), vec![0..5]);
    let error = RegexPattern::compile("secret-text[", RegexOptions::default(), &RUN).unwrap_err();
    assert!(!format!("{error} {error:?}").contains("secret-text"));
    assert!(!format!("{:?}", re("secret-text")).contains("secret-text"));
}

#[test]
fn bounded_compile_nested_and_expanded_program_limits() {
    let compile = |s| RegexPattern::compile(s, RegexOptions::default(), &RUN);
    assert_eq!(compile("").unwrap_err(), RegexError::EmptyPattern);
    let limit = "x".repeat(MAX_REGEX_PATTERN_BYTES);
    assert!(compile(&limit).is_ok());
    let over = format!("{limit}x");
    let error = compile(&over).unwrap_err();
    assert_eq!(error, RegexError::PatternTooLarge { bytes: over.len() });
    let nested = format!("{}a{}", "(".repeat(80), ")".repeat(80));
    assert!(matches!(
        compile(&nested),
        Err(RegexError::Syntax {
            issue: RegexSyntaxIssue::NestingLimit,
            ..
        })
    ));
    assert_eq!(
        compile(r"a{4294967295}").unwrap_err(),
        RegexError::ProgramTooLarge
    );
}

#[test]
fn explicit_result_and_snapshot_limits_at_boundary() {
    let value = doc("ababa");
    let p = re("a");
    let capped = value.find_regex(&p, 2, &RUN).unwrap();
    assert_eq!(capped.ranges(), &[0..1, 2..3]);
    assert!(capped.truncated());
    let exact = value.find_regex(&p, 3, &RUN).unwrap();
    assert_eq!(exact.ranges(), &[0..1, 2..3, 4..5]);
    assert!(!exact.truncated());
    for cap in [0, MAX_REGEX_MATCHES + 1, usize::MAX] {
        assert_eq!(
            value.find_regex(&p, cap, &RUN).unwrap_err(),
            RegexError::InvalidMatchLimit { limit: cap }
        );
    }
    let abundant = doc(&"a".repeat(MAX_REGEX_MATCHES + 1));
    let capped = abundant.find_regex(&p, MAX_REGEX_MATCHES, &RUN).unwrap();
    assert_eq!(capped.ranges().len(), MAX_REGEX_MATCHES);
    assert!(capped.truncated());
    let limit = doc(&"x".repeat(MAX_REGEX_SNAPSHOT_BYTES as usize));
    assert_eq!(
        limit.find_regex(&re(r"\Ax"), 1, &RUN).unwrap().ranges(),
        std::slice::from_ref(&(0..1))
    );
    // A real long-line regex, not just an anchored match that inspects one byte.
    let run = limit.find_regex(&re(r"\S+"), 1, &RUN).unwrap();
    assert_eq!(
        run.ranges(),
        std::slice::from_ref(&(0..MAX_REGEX_SNAPSHOT_BYTES))
    );
    assert!(!run.truncated());
    let over = doc(&"x".repeat(MAX_REGEX_SNAPSHOT_BYTES as usize + 1));
    assert_eq!(
        over.find_regex(&p, 1, &RUN).unwrap_err(),
        RegexError::DocumentTooLarge {
            bytes: MAX_REGEX_SNAPSHOT_BYTES + 1
        }
    );
}

#[test]
fn whole_query_work_limit_never_turns_into_a_false_no_match() {
    let value = doc(&"a".repeat(128 * 1024));
    // First branch has to consider a long suffix before the small match.
    let query = re(r"a.*z|a");
    assert!(value.find_regex(&query, 1, &RUN).unwrap().truncated());
    assert_eq!(
        value
            .find_regex(&query, MAX_REGEX_MATCHES, &RUN)
            .unwrap_err(),
        RegexError::WorkLimit
    );
    assert_eq!(value.len_bytes(), 128 * 1024);
    assert!(!value.is_dirty());
}

#[test]
fn compile_and_match_respect_precancel_without_a_false_success() {
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        RegexPattern::compile("[", RegexOptions::default(), &cancelled).unwrap_err(),
        RegexError::Cancelled
    );
    assert_eq!(
        doc("a").find_regex(&re("a"), 1, &cancelled).unwrap_err(),
        RegexError::Cancelled
    );
}

struct Tmp(PathBuf);
impl Tmp {
    fn new() -> Self {
        static ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let root = std::env::temp_dir();
        loop {
            let id = ID.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!("forma-text-regex-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create test folder: {e}"),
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
fn finds_in_real_utf16_bom_mixed_eol_file_without_hidden_mutations() {
    let dir = Tmp::new();
    for big_endian in [false, true] {
        let path = dir.0.join(format!("{big_endian}.txt"));
        let mut raw = if big_endian {
            vec![0xfe, 0xff]
        } else {
            vec![0xff, 0xfe]
        };
        for c in "ю\r\n猫🙂\rδ\n終".encode_utf16() {
            raw.extend(if big_endian {
                c.to_be_bytes()
            } else {
                c.to_le_bytes()
            });
        }
        fs::write(&path, &raw).unwrap();
        let mut value = Document::open(&path).unwrap();
        let first = search(&value, r"(?m)^\p{Han}.?$");
        assert_eq!(first.ranges(), &[3..10, 14..17]);
        assert!(value.has_bom());
        assert!(!value.is_dirty());
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert!(!value.undo());
        // Search reads the unsaved in-memory revision, not the current path.
        value.insert(3, "彡").unwrap();
        assert_eq!(ranges(&value, r"彡\p{Han}🙂"), vec![3..13]);
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert!(!first.is_current(&value));
        assert!(value.undo());
        assert!(first.is_current(&value));
        assert!(value.redo());
        assert_eq!(fs::read(&path).unwrap(), raw);
    }
}

#[test]
fn differential_against_upstream_pikevm_with_priority_cycles_and_unicode() {
    let patterns = [
        r"(?:a?)*",
        r"(?:a*?)*",
        r"(?:a?)+?",
        r"(?m:^)a?",
        r"(?m:^)|(?m:$)",
        r"(?m:^.*?$)",
        r"\A(?:a|β)*\z",
        r"(?:a|ab|β)+?",
        r"(?:ab|a|β)+",
        r"(?:\B|é)+",
        r"\b{start}.*?\b{end}",
        r"(?-u:\b)a?",
        r"\w|\s|\d",
        r"\p{Han}+|\P{ASCII}",
        r"[a-z&&[^m]]",
        r"[a&&b]",
        r"(?i:σ+)|(?i:é+)",
        r"x|(?:$|a*?)",
        r"(?:.|\n){0,3}",
        r"(\w+?)(\d*)",
        r"(?:[aβ]?[1-9]{2,6}|猫?)*",
        r"((a|β){1,2}|ab+?){1,3}",
        r"\A|\z|a*?",
    ];
    let atoms = [
        "a", "b", "x", "β", "é", "Σ", "猫", "🙂", "_", "8", "\n", "\u{301}",
    ];
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut docs = vec![doc(""), doc("aaa"), doc("abβé\n猫🙂foo42\n\n")];
    for len in 1..=96 {
        let s: String = (0..len)
            .map(|_| atoms[(next() as usize) % atoms.len()])
            .collect();
        docs.push(doc(&s));
    }
    let mut count = 0;
    fn check(pattern: &str, values: &[Document], count: &mut usize) {
        let old = PikeVM::new(pattern).unwrap();
        let mut cache = old.create_cache();
        let new = re(pattern);
        for value in values {
            let text = value.text();
            let want: Vec<_> = old
                .find_iter(&mut cache, &text)
                .map(|m| m.start() as u64..m.end() as u64)
                .collect();
            let got = value.find_regex(&new, MAX_REGEX_MATCHES, &RUN).unwrap();
            assert_eq!(got.ranges(), want, "{pattern:?} / {text:?}");
            assert!(!got.truncated());
            *count += 1;
        }
    }
    for p in patterns {
        check(p, &docs, &mut count);
    }
    let terms = ["a", "b", "β", "猫", ".", "(?:)", r"\b", r"\d", "(?:a|aβ)"];
    let repeat = ["", "?", "??", "+", "*", "*?", "{0,2}", "{1,3}?"];
    for step in 0..64 {
        let mut term = || {
            format!(
                "(?:{}){}",
                terms[(next() as usize) % terms.len()],
                repeat[(next() as usize) % repeat.len()]
            )
        };
        let (a, b, c) = (term(), term(), term());
        let p = match step % 4 {
            0 => format!("(?:{a}|{b}){c}"),
            1 => format!("(?m:{a}{b}|{c}$)"),
            2 => format!("(?:{a}{b}|{c})*?"),
            _ => format!("(?:{a}|{b}{c})+"),
        };
        check(&p, &docs, &mut count);
    }
    assert!(count > 8_000);
}
