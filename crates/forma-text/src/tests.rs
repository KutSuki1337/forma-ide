use super::*;

#[test]
fn utf8_mixed_eols_bom_no_final_newline_exact_interactive_edits() {
    let source = b"\xef\xbb\xbfA\r\nB\nC\rD";
    let mut d = Document::from_bytes(source).unwrap();
    assert_eq!(d.text(), "A\nB\nC\nD");
    assert_eq!(d.preferred_eol(), LineEnding::Crlf); // first wins a three-way tie
    assert_eq!((d.line_count(), d.len_bytes()), (4, 7));
    assert_eq!(d.to_bytes().unwrap(), source);
    d.replace(2..3, "Б\n中").unwrap();
    assert_eq!(
        d.to_bytes().unwrap(),
        "\u{feff}A\r\nБ\r\n中\nC\rD".as_bytes()
    );
    assert!(d.undo());
    assert!(!d.is_dirty());
    assert_eq!(d.to_bytes().unwrap(), source);
    assert!(d.redo());
    assert!(d.is_dirty());
    d.delete(1..2).unwrap();
    assert_eq!(d.to_bytes().unwrap(), "\u{feff}AБ\r\n中\nC\rD".as_bytes());
}

#[test]
fn empty_marks_final_newlines_and_lone_cr() {
    for input in [
        "",
        "\u{feff}",
        "\r",
        "\n",
        "\r\n",
        "a\r\n\r",
        "\r\n\n",
        "\u{feff}\n\n",
    ] {
        let d = Document::from_bytes(input.as_bytes()).unwrap();
        assert_eq!(d.to_bytes().unwrap(), input.as_bytes());
        assert_eq!(
            d.line_count(),
            d.text().bytes().filter(|b| *b == b'\n').count() as u64 + 1
        );
    }
    let mut d = Document::from_bytes(b"x\ry").unwrap();
    assert_eq!(d.preferred_eol(), LineEnding::Cr);
    d.insert(1, "\n").unwrap();
    assert_eq!(d.to_bytes().unwrap(), b"x\r\ry");
    let d = Document::from_bytes(b"a\r\n").unwrap();
    assert_eq!(d.line(1).as_deref(), Some(""));
    assert_eq!(d.line(2), None);
    assert_eq!(d.position(2), Some((1, 0)));
    let e = Document::untitled();
    assert_eq!(e.line_slice(0, 0, 20).as_deref(), Some(""));
    assert_eq!(e.offset_at(0, u64::MAX), Some(0));
    assert_eq!(e.position(1), None);
}

fn utf16(raw: &str, e: Encoding, bom: bool) -> Vec<u8> {
    let mut bytes = if bom { e.bom().to_owned() } else { vec![] };
    for w in raw.encode_utf16() {
        let pair = if e == Encoding::Utf16Le {
            w.to_le_bytes()
        } else {
            w.to_be_bytes()
        };
        bytes.extend(pair);
    }
    bytes
}

#[test]
fn utf16_le_be_bom_optional_surrogate_pairs_exact() {
    for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
        for bom in [false, true] {
            let src = utf16("й\r\n中🙂\nE\u{301}", enc, bom);
            let mut d = if bom {
                Document::from_bytes(&src)
            } else {
                Document::from_bytes_with_encoding(&src, enc)
            }
            .unwrap();
            assert_eq!(d.to_bytes().unwrap(), src);
            let start = d.offset_at(1, 1).unwrap();
            let end = d.next_offset(start).unwrap();
            d.replace(start..end, "𐐷").unwrap();
            assert_eq!(d.position(start), Some((1, 1)));
            assert_eq!(d.previous_offset(end), Some(start));
            assert_eq!(d.to_bytes().unwrap(), utf16("й\r\n中𐐷\nE\u{301}", enc, bom));
        }
    }
}

#[test]
fn invalid_encodings_cannot_destroy_input() {
    assert!(matches!(
        Document::from_bytes(&[0xC0, 0xAF]),
        Err(Error::InvalidEncoding { .. })
    ));
    for b in [
        &[0xff, 0xfe, 0x00][..],
        &[0xfe, 0xff, 0xd8, 0x00],
        &[0xff, 0xfe, 0x00, 0xdc],
    ] {
        assert!(matches!(
            Document::from_bytes(b),
            Err(Error::InvalidEncoding { .. })
        ));
    }
    assert!(matches!(
        Document::from_bytes(b"a\0b\0"),
        Err(Error::EncodingRequired)
    ));
    assert!(matches!(
        Document::from_bytes_with_encoding(&[0xff, 0xfe], Encoding::Utf8),
        Err(Error::EncodingMismatch)
    ));
}

#[test]
fn explicit_legacy_codepages_no_loss_and_conversion_is_undoable() {
    let mut d =
        Document::from_bytes_with_encoding(b"\xcf\xf0\xe8\xe2\xe5\xf2\r\n", Encoding::Windows1251)
            .unwrap();
    assert_eq!(d.text(), "Привет\n");
    d.insert(0, "Ё").unwrap();
    assert_eq!(d.to_bytes().unwrap(), b"\xa8\xcf\xf0\xe8\xe2\xe5\xf2\r\n");
    assert!(matches!(
        d.insert(0, "中"),
        Err(Error::Unrepresentable { .. })
    ));
    assert!(d.undo());
    assert!(!d.is_dirty());
    assert!(d.redo());
    d.set_encoding(Encoding::Utf8, true).unwrap();
    d.insert(0, "中").unwrap();
    assert_eq!(d.to_bytes().unwrap(), "\u{feff}中ЁПривет\r\n".as_bytes());
    assert!(matches!(
        d.set_encoding(Encoding::Windows1251, false),
        Err(Error::Unrepresentable { .. })
    ));
    let d = Document::from_bytes_with_encoding(&[0x80, 0xe9], Encoding::Windows1252).unwrap();
    assert_eq!(d.text(), "€é");
    assert_eq!(d.to_bytes().unwrap(), [0x80, 0xe9]);
    assert!(Document::from_bytes_with_encoding(&[0x81], Encoding::Windows1252).is_err());
    assert!(Document::from_bytes_with_encoding(&[0x98], Encoding::Windows1251).is_err());
}

#[test]
fn edits_are_validated_before_discarding_redo() {
    let mut d = Document::from_bytes("a中b".as_bytes()).unwrap();
    d.insert(1, "界").unwrap();
    assert!(d.undo());
    for r in [2..4, 7..7, u64::MAX..u64::MAX, Range { start: 1, end: 0 }] {
        assert!(matches!(d.replace(r, "X"), Err(Error::InvalidRange { .. })));
    }
    assert!(!d.is_dirty());
    assert!(d.redo());
    assert_eq!(d.text(), "a界中b");
    assert!(d.undo());
    d.insert(1, "別").unwrap();
    assert!(!d.can_redo());
    assert_eq!(d.slice(1..4).unwrap(), "別");
}

#[test]
fn cursor_rank_select_and_bounded_horizontal_view() {
    let s = format!("{}中🙂\r\n短\r\nabc\n", "x".repeat(90_001));
    let d = Document::from_bytes(s.as_bytes()).unwrap();
    assert_eq!(d.line_slice(0, 90_000, 2).unwrap(), "x中");
    assert_eq!(d.line_slice(0, 90_002, 999).unwrap(), "🙂");
    assert_eq!(d.line_slice(0, u64::MAX, 5).unwrap(), "");
    assert_eq!(d.position(90_002), None); // inside 中
    for (row, col) in [
        (0, 0),
        (0, 90_001),
        (0, 90_003),
        (1, 0),
        (1, 1),
        (2, 3),
        (3, 0),
    ] {
        let off = d.offset_at(row, col).unwrap();
        assert_eq!(d.position(off), Some((row, col)));
    }
    assert_eq!(d.previous_offset(0), None);
    assert_eq!(d.next_offset(d.len_bytes()), None);
    assert_eq!(d.line_slice(999, 0, 10), None);
}

#[test]
fn randomized_edits_match_independent_flat_reference_and_keep_avl_balanced() {
    let seed = "abcdef中🙂\n";
    let mut flat = seed.repeat(2300);
    let mut d = Document::from_bytes(flat.as_bytes()).unwrap();
    let mut state = 0x696b_75ee_204d_19a3u64;
    let mut rand = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        state >> 32
    };
    let v = ["", "\n", "δ", "abcdef", "foo\n中𐐷", "\u{0301}", seed];
    for run in 0..1800 {
        let mut a = rand() as usize % (flat.len() + 1);
        while !flat.is_char_boundary(a) {
            a -= 1;
        }
        let mut b = (a + (rand() % 21) as usize).min(flat.len());
        while !flat.is_char_boundary(b) {
            b -= 1;
        }
        let text = v[(rand() as usize) % v.len()];
        d.replace(a as u64..b as u64, text).unwrap();
        flat.replace_range(a..b, text);
        if run % 37 == 0 {
            d.current.rope.assert_invariants();
            assert_eq!(d.text(), flat);
            assert_eq!(d.to_bytes().unwrap(), flat.as_bytes());
            for n in [0, d.line_count() / 2, d.line_count() - 1] {
                assert_eq!(
                    d.line(n).unwrap(),
                    flat.split('\n').nth(n as usize).unwrap()
                );
            }
        }
    }
    assert_eq!(d.text(), flat);
    d.current.rope.assert_invariants();
}

#[test]
fn snapshot_clones_do_not_see_later_edits() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Document>();
    let mut d = Document::from_bytes(b"x\r\n").unwrap();
    let original = d.clone();
    d.insert(0, "big").unwrap();
    let branch = d.clone();
    d.undo();
    d.insert(0, "other").unwrap();
    assert_eq!(original.to_bytes().unwrap(), b"x\r\n");
    assert_eq!(branch.to_bytes().unwrap(), b"bigx\r\n");
}

#[test]
fn history_weight_eviction_preserves_last_edit_and_redo_budget() {
    // Exercise history bookkeeping without allocating a large fixture.
    let mut d = Document::untitled();
    d.commit((*d.current).clone(), HISTORY_WEIGHT_LIMIT / 2);
    d.commit((*d.current).clone(), HISTORY_WEIGHT_LIMIT / 2);
    assert_eq!(d.past.len(), 2);
    d.commit((*d.current).clone(), 2);
    assert_eq!(d.past.len(), 2);
    assert_eq!(d.past_weight, HISTORY_WEIGHT_LIMIT / 2 + 2);
    assert!(d.undo());
    assert!(d.undo());
    assert!(!d.undo());
    assert_eq!(d.past_weight, 0);
    assert!(d.redo());
    assert!(d.redo());
    assert!(!d.redo());
    d.commit((*d.current).clone(), HISTORY_WEIGHT_LIMIT + 1);
    assert_eq!(d.past.len(), 1);
    assert!(d.undo());
    assert_eq!(d.past_weight, 0);
}

#[test]
fn editing_between_lone_cr_and_lf_retokenizes_only_the_new_seam() {
    let source = b"A\rX\nB\rZ\nC";
    let mut d = Document::from_bytes(source).unwrap();
    d.delete(2..3).unwrap();
    assert_eq!(d.to_bytes().unwrap(), b"A\r\nB\rZ\nC");
    let reopened = Document::from_bytes(&d.to_bytes().unwrap()).unwrap();
    assert_eq!(d.text(), reopened.text());
    assert_eq!(d.line_count(), reopened.line_count());
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), source);
    let mut d = Document::from_bytes(b"X\nY").unwrap();
    d.insert(1, "\r").unwrap(); // a literal CR in front of existing LF
    assert_eq!(d.text(), "X\nY");
    assert_eq!(d.to_bytes().unwrap(), b"X\r\nY");
}

#[test]
fn ambiguous_utf32_marks_require_explicit_selection() {
    assert!(matches!(
        Document::from_bytes(&[0xff, 0xfe, 0, 0, 0x41, 0, 0, 0]),
        Err(Error::EncodingRequired)
    ));
    let d = Document::from_bytes_with_encoding(&[0xff, 0xfe, 0, 0], Encoding::Utf16Le).unwrap();
    assert_eq!(d.text(), "\0");
}
