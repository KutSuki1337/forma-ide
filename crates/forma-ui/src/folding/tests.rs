use super::*;
use serde_json::{json, Value};

const SIMPLE: &str = "outer α {\n  inner 中 {\n    secret\n  }\n  parent text\n}\nclear\n";

fn row_at(src: &str, byte: usize) -> usize {
    1 + src.as_bytes()[..byte]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
}
fn wire_range(src: &str, start: usize, end: usize) -> Value {
    json!({"start_byte":start,"end_byte":end,"start_line":row_at(src,start),
        "end_line":row_at(src,end-1),"kind":"block"})
}
fn reply(lang: Language, src: &str, ranges: &[Value]) -> Value {
    json!({"schema_version":1,"language":lang.arg(),
        "coordinate_system":"normalized-utf8-bytes;half-open;one-based-inclusive-lines",
        "source_bytes":src.len(),"complete":true,"complete_until":src.len(),
        "diagnostics":[],"ranges":ranges})
}
fn encoded(x: &Value) -> Vec<u8> {
    serde_json::to_vec(x).unwrap()
}
fn map(lang: Language, src: &str, raw: &Value) -> FoldMap {
    FoldMap::parse_json(lang, src, &encoded(raw)).unwrap()
}
fn rev(lang: Language, src: &str) -> Revision {
    Revision {
        tab: 1,
        generation: 11,
        language: Some(lang),
        source_bytes: src.len() as u64,
        source_rows: 1 + src.bytes().filter(|&b| b == b'\n').count() as u64,
    }
}
fn install(state: &mut FoldState, v: Revision, value: FoldMap) {
    let t = state.begin(v).unwrap();
    assert!(state.apply(t, v, Some(value)));
}
fn shown(state: &FoldState, v: Revision) -> Vec<u64> {
    let view = state.view(v);
    (0..view.visible_rows())
        .map(|r| view.source_row(r).unwrap())
        .collect()
}
fn nested() -> (Revision, FoldMap) {
    let a = SIMPLE.find('{').unwrap();
    let b = SIMPLE[a + 1..].find('{').unwrap() + a + 1;
    let c = SIMPLE.find('}').unwrap() + 1;
    let d = SIMPLE.rfind('}').unwrap() + 1;
    let lang = Language::Rust;
    (
        rev(lang, SIMPLE),
        map(
            lang,
            SIMPLE,
            &reply(
                lang,
                SIMPLE,
                &[wire_range(SIMPLE, a, d), wire_range(SIMPLE, b, c)],
            ),
        ),
    )
}

#[test]
fn sticky_selects_only_the_innermost_complete_open_block_above_the_viewport() {
    let source = "fn outer() {\n  context();\n  if inner() {\n    call(\n      \"示例\",\n    );\n  }\n  after();\n}\npeer();\n";
    let document = Document::from_bytes(source.as_bytes()).unwrap();
    let language = Language::Rust;
    let rev = rev(language, source);
    let outer = wire_range(
        source,
        source.find('{').unwrap(),
        source.rfind('}').unwrap() + 1,
    );
    let inner = wire_range(
        source,
        source.rfind('{').unwrap(),
        source.find('}').unwrap() + 1,
    );
    let mut group = wire_range(
        source,
        source.find("call(").unwrap() + 4,
        source.find(");\n  }").unwrap() + 1,
    );
    group["kind"] = json!("group");
    let raw = reply(language, source, &[outer, inner, group]);
    let mut folds = FoldState::default();
    install(&mut folds, rev, map(language, source, &raw));
    let sticky = |s: &FoldState, at: u64| {
        s.view(rev)
            .sticky_header_at(&document, at)
            .map(|h| h.header)
    };
    assert_eq!(
        (0..document.line_count())
            .map(|r| sticky(&folds, r))
            .collect::<Vec<_>>(),
        [
            None,
            Some(0),
            Some(0),
            Some(2),
            Some(2),
            Some(2),
            Some(2),
            Some(0),
            Some(0),
            None,
            None
        ],
    );
    assert_eq!(folds.toggle_source(rev, 2), Some(true));
    assert_eq!(folds.view(rev).source_row(3), Some(7));
    assert_eq!(sticky(&folds, 3), Some(0));
    assert_eq!(folds.toggle_source(rev, 0), Some(true));
    assert_eq!(folds.view(rev).source_row(1), Some(9));
    assert_eq!(sticky(&folds, 1), None);
    assert_eq!(sticky(&folds, u64::MAX), None);
}

#[test]
fn sticky_never_uses_pending_partial_stale_or_incompatible_geometry() {
    let source =
        "class Root:\n    def inner(self):\n        return 'é'\n    tail = 3\noutside = 4\n";
    let document = Document::from_bytes(source.as_bytes()).unwrap();
    let language = Language::Python;
    let revision = rev(language, source);
    let outer = wire_range(
        source,
        source.find(':').unwrap(),
        source.find("outside").unwrap() - 1,
    );
    let inner = wire_range(
        source,
        source.find("self):").unwrap() + 5,
        source.find("    tail").unwrap() - 1,
    );
    let mut raw = reply(language, source, &[outer, inner]);
    let mut folds = FoldState::default();
    let get = |s: &FoldState, revision: Revision| {
        s.view(revision)
            .sticky_header_at(&document, 2)
            .map(|h| h.header)
    };
    assert_eq!(get(&folds, revision), None);
    let ticket = folds.begin(revision).unwrap();
    assert_eq!(get(&folds, revision), None);
    assert!(folds.apply(ticket, revision, Some(map(language, source, &raw))));
    assert_eq!(get(&folds, revision), Some(1));
    let other_doc = Document::from_bytes(b"one\ntwo\nthree").unwrap();
    assert!(folds
        .view(revision)
        .sticky_header_at(&other_doc, 2)
        .is_none());
    assert_eq!(
        get(
            &folds,
            Revision {
                generation: revision.generation + 1,
                ..revision
            }
        ),
        None
    );
    assert_eq!(
        get(
            &folds,
            Revision {
                tab: revision.tab + 1,
                ..revision
            }
        ),
        None
    );
    raw["complete"] = json!(false);
    raw["diagnostics"] = json!([{"start_byte":source.len(),"end_byte":source.len(),"code":"PY-FOLD-UNCLOSED-SUITE"}]);
    install(&mut folds, revision, map(language, source, &raw));
    assert_eq!(folds.view(revision).status(), Status::Partial);
    assert!(folds.view(revision).foldable_at(1).is_some());
    assert_eq!(get(&folds, revision), None);
}

#[test]
fn collapse_nested_rows_and_move_by_display_rows_without_mutating_the_map() {
    let (v, m) = nested();
    assert_eq!(m.ranges()[1].parent, Some(0));
    let mut state = FoldState::default();
    install(&mut state, v, m.clone());
    assert_eq!(shown(&state, v), (0..8).collect::<Vec<_>>());
    assert_eq!(state.toggle_source(v, 1), Some(true));
    assert_eq!(shown(&state, v), [0, 1, 4, 5, 6, 7]);
    let view = state.view(v);
    assert_eq!(view.move_visible(1, 1), Some(4));
    assert_eq!(view.move_visible(4, -1), Some(1));
    assert_eq!(
        view.display_row(2),
        Some(SourcePosition::Hidden {
            anchor_source: 1,
            anchor_display: 1
        })
    );
    assert_eq!(view.display_row(4), Some(SourcePosition::Visible(2)));
    assert!(view.foldable_at(1).unwrap().collapsed);
    assert_eq!(state.toggle_source(v, 0), Some(true));
    assert_eq!(shown(&state, v), [0, 6, 7]);
    assert!(state.view(v).foldable_at(1).is_none());
    assert_eq!(state.toggle_source(v, 1), None);
    assert_eq!(state.toggle_source(v, 0), Some(false));
    assert_eq!(shown(&state, v), [0, 1, 4, 5, 6, 7]);
    assert_eq!(
        m.ranges()[1].bytes,
        SIMPLE[0..]
            .find("inner 中 {")
            .map(|i| (i + "inner 中 ".len()) as u32)
            .unwrap()..(SIMPLE.find('}').unwrap() + 1) as u32
    );
}

#[test]
fn reveal_jump_or_selection_unfolds_hidden_ancestors_but_not_unrelated_ranges() {
    let (v, m) = nested();
    let mut state = FoldState::default();
    install(&mut state, v, m);
    state.toggle_source(v, 1);
    state.toggle_source(v, 0);
    assert_eq!(state.reveal_source(v, 4), 1); // reveal the outer body, not the inner body
    assert_eq!(shown(&state, v), [0, 1, 4, 5, 6, 7]);
    state.toggle_source(v, 0);
    assert_eq!(state.reveal_source(v, 2), 2);
    assert_eq!(shown(&state, v), (0..8).collect::<Vec<_>>());
    assert_eq!(state.reveal_rows(v, 8..=9), 0);

    let s = "first {\na\n} next {\nb\n}\nlast\n";
    let p = rev(Language::Rust, s);
    let (a, b) = (s.find('}').unwrap(), s.rfind('{').unwrap());
    let g = [
        wire_range(s, s.find('{').unwrap(), a + 1),
        wire_range(s, b, s.rfind('}').unwrap() + 1),
    ];
    install(
        &mut state,
        p,
        map(Language::Rust, s, &reply(Language::Rust, s, &g)),
    );
    state.toggle_source(p, 2);
    state.toggle_source(p, 0);
    assert_eq!(shown(&state, p), [0, 5, 6]); // the second header is on the first fold's last row
    assert_eq!(
        state.view(p).display_row(4),
        Some(SourcePosition::Hidden {
            anchor_source: 0,
            anchor_display: 0
        })
    );
    assert_eq!(state.toggle_source(p, 2), None);
    assert_eq!(state.reveal_rows(p, 0..=5), 2); // both endpoints were already visible
    assert_eq!(shown(&state, p), (0..7).collect::<Vec<_>>());
}

#[test]
fn normalized_unicode_byte_jump_handles_utf16_mixed_endings_and_column_boundaries() {
    let physical = "preamble\r\nα {\r  🧵 中\n  e\u{301}\r\n}\n";
    for le in [false, true] {
        let mut bytes = if le {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        for w in physical.encode_utf16() {
            bytes.extend(if le { w.to_le_bytes() } else { w.to_be_bytes() });
        }
        let doc = Document::from_bytes(&bytes).unwrap();
        let s = doc.text();
        assert!(!s.contains('\r'));
        let v = rev(Language::Rust, &s);
        let f = wire_range(&s, s.find('{').unwrap(), s.rfind('}').unwrap() + 1);
        let mut state = FoldState::default();
        install(
            &mut state,
            v,
            map(Language::Rust, &s, &reply(Language::Rust, &s, &[f])),
        );
        assert_eq!(state.toggle_source(v, 1), Some(true));
        let target = s.find('中').unwrap() as u64;
        assert_eq!(state.reveal_bytes(v, &doc, target + 1..target + 1), 0);
        assert!(matches!(
            state.view(v).display_row(2),
            Some(SourcePosition::Hidden { .. })
        ));
        assert_eq!(state.reveal_bytes(v, &doc, target..target), 1);
        assert_eq!(
            state.view(v).display_row(2),
            Some(SourcePosition::Visible(2))
        );
        assert_eq!(doc.to_bytes().unwrap(), bytes);
    }
}

#[test]
fn same_length_edits_tab_switch_duplicates_and_retries_reject_stale_tickets() {
    let (a, m) = nested();
    let mut state = FoldState::default();
    install(&mut state, a, m.clone());
    state.toggle_source(a, 0);
    let expired = state.begin(a).unwrap();
    let new = Revision {
        generation: a.generation + 1,
        ..a
    }; // same length, line count and language
    assert_eq!(state.view(new).visible_rows(), new.source_rows); // paint even before observe
    assert!(!state.apply(expired, new, Some(m.clone())));
    assert_eq!(state.view(new).status(), Status::Plain);
    let first = state.begin(new).unwrap();
    let retry = state.begin(new).unwrap();
    assert_ne!(first, retry);
    assert!(!state.apply(first, new, Some(m.clone())));
    assert!(state.apply(retry, new, Some(m.clone())));
    assert!(!state.apply(retry, new, Some(m.clone()))); // consume a valid result only once
    assert_eq!(state.view(new).visible_rows(), new.source_rows);
    state.toggle_source(new, 0);
    let refresh = state.begin(new).unwrap();
    assert!(state.apply(refresh, new, Some(m.clone())));
    assert!(state.view(new).foldable_at(0).unwrap().collapsed);
    let away = state.begin(new).unwrap();
    assert!(state.observe(Revision { tab: 9, ..new }));
    assert!(state.observe(new));
    assert!(!state.apply(away, new, Some(m.clone())));
    assert_eq!(state.view(new).visible_rows(), new.source_rows);
    let owner = state.begin(new).unwrap();
    let mut another = FoldState::default();
    let other = Revision { tab: 2, ..new };
    another.begin(other).unwrap();
    assert!(!another.apply(owner, other, Some(m)));
    assert_eq!(another.view(other).status(), Status::Pending);
}

#[test]
fn partial_map_preserves_only_validated_prefix_and_diagnostic_while_bad_frames_are_rejected() {
    use wire::WireError as E;
    let s = "α {\n  x\n}\n broken {\n  incomplete";
    let l = Language::Rust;
    let good = wire_range(s, s.find('{').unwrap(), s.find('}').unwrap() + 1);
    let at = s.rfind('{').unwrap();
    let mut r = reply(l, s, std::slice::from_ref(&good));
    r["complete"] = json!(false);
    r["complete_until"] = json!(at);
    r["diagnostics"] =
        json!([{"code":"RS-FOLD-UNCLOSED-DELIMITER","start_byte":at,"end_byte":at+1}]);
    let mut state = FoldState::default();
    let v = rev(l, s);
    install(&mut state, v, map(l, s, &r));
    assert_eq!(state.view(v).status(), Status::Partial);
    assert_eq!(state.toggle_source(v, 0), Some(true));
    assert_eq!(state.toggle_source(v, 3), None);
    assert_eq!(shown(&state, v), [0, 3, 4]);

    let check = |key: &str, val: Value, err: E| {
        let mut r = r.clone();
        r[key] = val;
        assert_eq!(
            FoldMap::parse_json(l, s, &encoded(&r)).unwrap_err(),
            err,
            "{key}"
        );
    };
    check("schema_version", json!(2), E::Protocol);
    check("coordinate_system", json!("utf16"), E::Protocol);
    check("language", json!("python"), E::Protocol);
    check("source_bytes", json!(s.len() - 1), E::Extent);
    check("complete_until", json!(1), E::Extent);
    check("complete", json!(true), E::Extent);
    check("diagnostics", json!([]), E::Diagnostic);
    check(
        "diagnostics",
        json!([{"code":"PY-FOLD-LEXICAL","start_byte":at,"end_byte":at+1}]),
        E::Diagnostic,
    );
    let mut mid = good.clone();
    mid["start_byte"] = json!(1);
    check("ranges", json!([mid]), E::Range);
    let mut misline = good.clone();
    misline["end_line"] = json!(4);
    check("ranges", json!([misline]), E::Range);
    check("ranges", json!([good.clone(), good.clone()]), E::Order);
    check(
        "ranges",
        json!([good, wire_range(s, at, s.len())]),
        E::Range,
    );
    assert_eq!(
        FoldMap::parse_json(l, "\u{feff}x", b"{}").unwrap_err(),
        E::Source
    );
    assert_eq!(
        FoldMap::parse_json(l, s, &vec![0; 4 * 1024 * 1024 + 1]).unwrap_err(),
        E::Budget
    );
}

#[test]
fn byte_crossing_or_unsorted_ranges_cannot_hide_source_lines() {
    use wire::WireError as E;
    let s = "0123456789\nα multi\nCJK 行\nlast row\n";
    let l = Language::Python;
    let a = wire_range(s, 2, s.find("行").unwrap() + "行".len());
    let b = wire_range(s, s.find('α').unwrap(), s.find("last").unwrap() + 4);
    assert_eq!(
        FoldMap::parse_json(l, s, &encoded(&reply(l, s, &[a.clone(), b]))).unwrap_err(),
        E::Order
    );
    let inside = wire_range(s, s.find('α').unwrap(), s.find("行").unwrap() + "行".len());
    assert_eq!(
        FoldMap::parse_json(l, s, &encoded(&reply(l, s, &[inside, a]))).unwrap_err(),
        E::Order
    );
}

#[test]
fn large_and_unsupported_revisions_keep_constant_space_identity_mapping() {
    let mut state = FoldState::default();
    let v = Revision {
        tab: 7,
        generation: 2,
        language: Some(Language::Python),
        source_bytes: 1 << 40,
        source_rows: (1 << 35) + 8,
    };
    assert!(state.begin(v).is_none());
    let view = state.view(v);
    assert_eq!(view.visible_rows(), v.source_rows);
    assert_eq!(view.source_row((1 << 32) + 10), Some((1 << 32) + 10));
    assert_eq!(
        view.display_row(v.source_rows - 1),
        Some(SourcePosition::Visible(v.source_rows - 1))
    );
    assert_eq!(view.move_visible(0, i64::MAX), Some(v.source_rows - 1));
    assert!(view.source_row(v.source_rows).is_none());
    let v = Revision {
        tab: 9,
        generation: 2,
        language: None,
        source_bytes: 7,
        source_rows: 3,
    };
    assert!(state.begin(v).is_none());
    assert_eq!(state.view(v).status(), Status::Plain);
}

#[test]
fn cancel_pending_keeps_same_revision_map_and_disarms_late_response() {
    let (a, m) = nested();
    let mut state = FoldState::default();
    let ticket = state.begin(a).unwrap();
    assert!(state.cancel_pending(a));
    assert!(!state.apply(ticket, a, Some(m.clone())));
    assert_eq!(state.view(a).status(), Status::Plain);
    install(&mut state, a, m.clone());
    state.toggle_source(a, 0);
    let ticket = state.begin(a).unwrap();
    assert!(state.cancel_pending(a));
    assert!(!state.apply(ticket, a, None));
    assert_eq!(state.view(a).status(), Status::Ready);
    assert!(state.view(a).foldable_at(0).unwrap().collapsed);
    let ticket = state.begin(a).unwrap();
    let incompatible = map(Language::Rust, "", &reply(Language::Rust, "", &[]));
    assert!(state.apply(ticket, a, Some(incompatible)));
    assert!(state.view(a).foldable_at(0).unwrap().collapsed);
}

#[test]
fn projected_rows_match_a_row_by_row_oracle_under_random_toggle_and_reveal() {
    // The test oracle intentionally ignores the cumulative-interval algorithm.
    const N: usize = 40;
    let s = "text a\n".repeat(N - 1) + "text a";
    let geometry = [
        (0, 39),
        (1, 9),
        (3, 6),
        (10, 18),
        (14, 16),
        (19, 23),
        (24, 38),
        (25, 33),
        (28, 31),
    ];
    let cases: Vec<_> = geometry
        .iter()
        .map(|(a, b)| wire_range(&s, a * 7, b * 7 + 6))
        .collect();
    let v = rev(Language::Rust, &s);
    let mut state = FoldState::default();
    install(
        &mut state,
        v,
        map(Language::Rust, &s, &reply(Language::Rust, &s, &cases)),
    );
    let mut collapsed = [false; 9];
    let mut seed = 0x6741_1ae2_a1bc_102eu64;
    let random = |seed: &mut u64| {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed as usize
    };
    let hidden = |flags: &[bool; 9], row: usize| {
        geometry
            .iter()
            .zip(flags)
            .any(|(&(a, b), &x)| x && a < row && row <= b)
    };
    for _ in 0..800 {
        let a = random(&mut seed) % N;
        let b = random(&mut seed) % N;
        if random(&mut seed).is_multiple_of(3) {
            let from = a.min(b);
            let to = a.max(b);
            let mut expected = 0;
            for (&(head, tail), yes) in geometry.iter().zip(&mut collapsed) {
                if *yes && head < to && from <= tail {
                    expected += 1;
                    *yes = false;
                }
            }
            assert_eq!(state.reveal_rows(v, from as u64..=to as u64), expected);
        } else {
            // Randomly prefer a real fold header, but GUI blank/wrong rows
            // should leave visibility unchanged too.
            let row = if b.is_multiple_of(2) {
                geometry[b % geometry.len()].0
            } else {
                a
            };
            let expected = if hidden(&collapsed, row) {
                None
            } else {
                geometry.iter().position(|&(h, _)| h == row).map(|i| {
                    collapsed[i] = !collapsed[i];
                    collapsed[i]
                })
            };
            assert_eq!(state.toggle_source(v, row as u64), expected);
        }
        let expected = (0..N)
            .filter(|&r| !hidden(&collapsed, r))
            .collect::<Vec<_>>();
        let view = state.view(v);
        assert_eq!(
            shown(&state, v),
            expected.iter().map(|&r| r as u64).collect::<Vec<_>>()
        );
        for r in 0..N {
            let i = expected.partition_point(|&row| row < r);
            let want = if expected.get(i) == Some(&r) {
                SourcePosition::Visible(i as u64)
            } else {
                SourcePosition::Hidden {
                    anchor_source: expected[i - 1] as u64,
                    anchor_display: (i - 1) as u64,
                }
            };
            assert_eq!(view.display_row(r as u64), Some(want));
        }
    }
}

#[test]
fn lexical_only_languages_cannot_start_or_install_a_fold_map() {
    for language in [
        Language::JavaScript,
        Language::TypeScript,
        Language::C,
        Language::Cpp,
    ] {
        let source = "function x() {\n  return 1;\n}\n";
        let revision = rev(language, source);
        let mut state = FoldState::default();
        assert!(state.begin(revision).is_none());
        assert_eq!(state.view(revision).status(), Status::Plain);
        assert_eq!(
            FoldMap::parse_json(language, source, &encoded(&reply(language, source, &[])))
                .unwrap_err(),
            wire::WireError::Protocol,
        );
    }
}
