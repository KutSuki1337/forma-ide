use forma_text::{
    CellPoint, Document, Error, RectangleBounds,
    RectanglePadding::{Clamp, Space},
    RectangleSelection,
    RectangleText::{Rows, Uniform},
    MAX_RECT_COLUMN, MAX_RECT_LINE_BYTES, MAX_RECT_TAB_WIDTH,
};
use std::sync::atomic::AtomicBool;

static RUN: AtomicBool = AtomicBool::new(false);
fn cell(row: u64, column: u64) -> CellPoint {
    CellPoint { row, column }
}
fn rect(doc: &Document, a: CellPoint, b: CellPoint) -> RectangleSelection {
    doc.rectangle(a, b, 4, &RUN).unwrap()
}
fn utf16(raw: &str, le: bool) -> Vec<u8> {
    let mut bytes = if le {
        vec![0xff, 0xfe]
    } else {
        vec![0xfe, 0xff]
    };
    for ch in raw.encode_utf16() {
        bytes.extend(if le {
            ch.to_le_bytes()
        } else {
            ch.to_be_bytes()
        });
    }
    bytes
}

#[test]
fn turned_corners_keep_anchor_focus_and_enclose_whole_tabs_and_wide_clusters() {
    let source = "\t中ab\nx\tq\n😄z";
    let d = Document::from_bytes(source.as_bytes()).unwrap();
    let a = cell(2, 5);
    let b = cell(0, 2);
    let r = rect(&d, a, b);
    assert_eq!(r.anchor(), a);
    assert_eq!(r.active(), b);
    assert_eq!(
        r.bounds(),
        RectangleBounds {
            top: 0,
            bottom: 2,
            left: 2,
            right: 5
        }
    );
    let display = r
        .rows()
        .iter()
        .map(|x| {
            (
                x.row,
                d.slice(x.range.clone()).unwrap(),
                x.start_cell,
                x.end_cell,
                x.line_cells,
                x.pad_left,
                x.pad_right,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        display,
        [
            (0, "\t中".to_owned(), 0, 6, 8, 0, 0),
            (1, "\tq".to_owned(), 1, 5, 5, 0, 0),
            (2, "z".to_owned(), 2, 3, 3, 0, 2),
        ]
    );
    assert_eq!(rect(&d, b, a).rows(), r.rows());
    let other = d.rectangle(cell(0, 5), cell(1, 7), 8, &RUN).unwrap();
    for x in other.rows() {
        assert_eq!(d.slice(x.range.clone()).unwrap(), "\t");
        assert_eq!(x.end_cell, 8);
    }
}

#[test]
fn nearest_caret_edge_is_deterministic_for_tabs_wide_graphemes_and_virtual_cells() {
    let source = "\t中👩\u{200d}🚀e\u{301}";
    let d = Document::from_bytes(source.as_bytes()).unwrap();
    let after_tab = source.find('中').unwrap() as u64;
    let after_wide = source.find('👩').unwrap() as u64;
    let after_emoji = source.find('e').unwrap() as u64;
    for (col, offset, actual, padding) in [
        (0, 0, 0, 0),
        (1, 0, 0, 0),
        (2, 0, 0, 0),
        (3, after_tab, 4, 0),
        (4, after_tab, 4, 0),
        (5, after_tab, 4, 0),
        (6, after_wide, 6, 0),
        (7, after_wide, 6, 0),
        (8, after_emoji, 8, 0),
        (9, source.len() as u64, 9, 0),
        (12, source.len() as u64, 9, 3),
    ] {
        let c = rect(&d, cell(0, col), cell(0, col));
        let r = &c.rows()[0];
        assert_eq!(
            (r.range.clone(), r.start_cell, r.end_cell, r.pad_left),
            (offset..offset, actual, actual, padding),
            "column {col}"
        );
        assert_eq!(r.pad_right, 0);
    }
}

#[test]
fn combining_wide_emoji_and_regional_indicator_clusters_are_never_cut() {
    let source = "\u{301}e\u{301}·🇰🇬👩\u{200d}🚀";
    let d = Document::from_bytes(source.as_bytes()).unwrap();
    for (left, right, want, width) in [
        (0, 1, "\u{301}", 1),
        (1, 2, "e\u{301}", 1),
        (2, 3, "·", 1),
        (4, 5, "🇰🇬", 2),
        (6, 7, "👩\u{200d}🚀", 2),
    ] {
        let rect = rect(&d, cell(0, left), cell(0, right));
        let r = &rect.rows()[0];
        assert_eq!(d.slice(r.range.clone()).unwrap(), want);
        assert_eq!(r.end_cell - r.start_cell, width);
    }

    // 'e' ends a 4 KiB rope leaf; the combining accent is in the next leaf.
    let s = format!("{}e\u{301}x", "s".repeat(4095));
    let d = Document::from_bytes(s.as_bytes()).unwrap();
    let rr = rect(&d, cell(0, 4095), cell(0, 4096));
    assert_eq!(rr.rows()[0].range, 4095..4098);
    assert_eq!(d.slice(rr.rows()[0].range.clone()).unwrap(), "e\u{301}");
}

#[test]
fn short_and_empty_rows_stay_virtual_until_explicit_padding_utf16_undo_redo() {
    let source = "a\r\n\r中Z\nx";
    let padded = "a  *\r\n   *\r中Z*\nx  *";
    let unpadded = "aQ\r\nQ\r中ZQ\nxQ";
    for le in [true, false] {
        let raw = utf16(source, le);
        let mut d = Document::from_bytes(&raw).unwrap();
        let selection = rect(&d, cell(0, 3), cell(3, 5));
        assert_eq!(
            selection
                .rows()
                .iter()
                .map(|r| (r.range.is_empty(), r.pad_left, r.pad_right))
                .collect::<Vec<_>>(),
            [(true, 2, 2), (true, 3, 2), (true, 0, 2), (true, 2, 2)]
        );
        assert_eq!(d.to_bytes().unwrap(), raw);
        let no = d
            .edit_rectangle(&selection, Uniform(""), Space, &RUN)
            .unwrap();
        assert!(!no.changed);
        assert!(!d.can_undo() && !d.is_dirty());
        let plan = d
            .prepare_rectangle_edit(&selection, Uniform("*"), Space, &RUN)
            .unwrap();
        assert_eq!(d.to_bytes().unwrap(), raw);
        let done = d.apply_edit_batch(plan).unwrap();
        assert!(done.changed);
        assert_eq!(done.carets.len(), 4);
        assert_eq!(d.to_bytes().unwrap(), utf16(padded, le));
        assert!(d.undo());
        assert_eq!(d.to_bytes().unwrap(), raw);
        assert!(d.redo());
        assert_eq!(d.to_bytes().unwrap(), utf16(padded, le));
        assert!(d.undo());
        d.edit_rectangle(&selection, Uniform("Q"), Clamp, &RUN)
            .unwrap();
        assert_eq!(d.to_bytes().unwrap(), utf16(unpadded, le));
    }
}

#[test]
fn reverse_row_paste_uses_source_order_and_deletion_never_pads_virtual_rows() {
    let mut d = Document::from_bytes(b"aaaa\r\nbbbb\rcccc").unwrap();
    let r = rect(&d, cell(2, 3), cell(0, 1));
    d.edit_rectangle(&r, Rows(&["中", "✨", ""]), Clamp, &RUN)
        .unwrap();
    assert_eq!(d.to_bytes().unwrap(), "a中a\r\nb✨b\rcc".as_bytes());
    assert!(d.undo() && !d.can_undo());
    assert_eq!(d.to_bytes().unwrap(), b"aaaa\r\nbbbb\rcccc");

    let mut d = Document::from_bytes("ab\r\n\r中z\nx".as_bytes()).unwrap();
    let r = rect(&d, cell(0, 1), cell(3, 2));
    d.edit_rectangle(&r, Uniform(""), Space, &RUN).unwrap();
    assert_eq!(d.to_bytes().unwrap(), b"a\r\n\rz\nx");
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), "ab\r\n\r中z\nx".as_bytes());
}

#[test]
fn post_edit_cursor_does_not_cut_a_newly_fused_grapheme() {
    let mut d = Document::from_bytes("👩🚀\n".as_bytes()).unwrap();
    let r = rect(&d, cell(0, 2), cell(0, 2));
    assert_eq!(r.rows()[0].range, 4..4);
    let result = d
        .edit_rectangle(&r, Uniform("\u{200d}"), Clamp, &RUN)
        .unwrap();
    assert_eq!(d.text(), "👩\u{200d}🚀\n");
    assert_eq!(result.carets, [11]); // not byte 7 inside the newly formed EGC
    assert_eq!(result.unique_carets, [11]);
    assert!(d.undo() && !d.can_undo());
    assert_eq!(d.text(), "👩🚀\n");
    assert!(d.redo());
    assert_eq!(d.text(), "👩\u{200d}🚀\n");
}

#[test]
fn rectangle_and_prepared_paste_reject_same_length_stale_sources_and_invalid_rows() {
    let mut d = Document::from_bytes(b"abc\nxyz").unwrap();
    let r = rect(&d, cell(0, 1), cell(1, 2));
    let p = d
        .prepare_rectangle_edit(&r, Uniform("Q"), Clamp, &RUN)
        .unwrap();
    assert!(matches!(
        d.prepare_rectangle_edit(&r, Rows(&["one"]), Clamp, &RUN),
        Err(Error::InvalidRectangle(_))
    ));
    assert!(matches!(
        d.prepare_rectangle_edit(&r, Uniform("x\ny"), Clamp, &RUN),
        Err(Error::InvalidRectangle(_))
    ));
    assert!(matches!(
        d.prepare_rectangle_edit(&r, Rows(&["ok", "x\r"]), Clamp, &RUN),
        Err(Error::InvalidRectangle(_))
    ));
    d.replace(0..1, "d").unwrap();
    assert!(matches!(d.apply_edit_batch(p), Err(Error::StaleEdit)));
    assert!(matches!(
        d.prepare_rectangle_edit(&r, Uniform("Q"), Clamp, &RUN),
        Err(Error::StaleEdit)
    ));
    assert_eq!(d.text(), "dbc\nxyz");
    assert!(d.undo() && !d.can_undo());
    assert_eq!(d.text(), "abc\nxyz");
}

#[test]
fn caps_and_cancel_are_checked_before_allocating_or_mutating_the_live_document() {
    let d = Document::from_bytes(b"a").unwrap();
    for t in [0, MAX_RECT_TAB_WIDTH + 1] {
        assert!(matches!(
            d.rectangle(cell(0, 0), cell(0, 2), t, &RUN),
            Err(Error::InvalidRectangle(_))
        ));
    }
    assert!(matches!(
        d.rectangle(cell(0, 0), cell(1, 2), 4, &RUN),
        Err(Error::InvalidRectangle(_))
    ));
    assert!(matches!(
        d.rectangle(cell(0, 0), cell(0, MAX_RECT_COLUMN + 1), 4, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        d.rectangle(cell(0, 0), cell(0, 0), 4, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));

    let many = Document::from_bytes(&[b'\n'; 1024]).unwrap();
    assert!(matches!(
        many.rectangle(cell(0, 0), cell(1024, 0), 4, &RUN),
        Err(Error::Limit(_))
    ));
    assert_eq!(
        many.rectangle(cell(0, 0), cell(1023, 0), 4, &RUN)
            .unwrap()
            .rows()
            .len(),
        1024
    );

    let one = Document::from_bytes(&vec![b'a'; (MAX_RECT_LINE_BYTES + 1) as usize]).unwrap();
    assert!(matches!(
        one.rectangle(cell(0, 0), cell(0, 1), 4, &RUN),
        Err(Error::Limit(_))
    ));
    let s = ("a".repeat(MAX_RECT_LINE_BYTES as usize) + "\n").repeat(5);
    let d = Document::from_bytes(s.as_bytes()).unwrap();
    assert!(matches!(
        d.rectangle(cell(0, 0), cell(4, 1), 4, &RUN),
        Err(Error::Limit(_))
    ));

    let mut p = Document::from_bytes(b"\n\n\n\n").unwrap();
    let r = rect(
        &p,
        cell(0, MAX_RECT_COLUMN - 1),
        cell(4, MAX_RECT_COLUMN - 1),
    );
    assert!(matches!(
        p.edit_rectangle(&r, Uniform("x"), Space, &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        p.edit_rectangle(&r, Uniform("x"), Clamp, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert!(!p.can_undo() && !p.is_dirty());
}

#[test]
fn rect_delete_retokenizes_a_new_crlf_seam_and_coalesces_output_carets() {
    let source = b"\xef\xbb\xbfA\rX\nB";
    let mut d = Document::from_bytes(source).unwrap();
    let r = rect(&d, cell(2, 1), cell(1, 0));
    let out = d.edit_rectangle(&r, Uniform(""), Space, &RUN).unwrap();
    assert_eq!(d.text(), "A\n");
    assert_eq!(d.to_bytes().unwrap(), b"\xef\xbb\xbfA\r\n");
    assert_eq!(d.line_count(), 2);
    assert_eq!(out.carets, [2, 2]);
    assert_eq!(out.unique_carets, [2]);
    assert!(d.undo() && !d.can_undo());
    assert_eq!(d.to_bytes().unwrap(), source);
}
