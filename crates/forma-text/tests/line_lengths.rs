use forma_text::Document;

#[test]
fn retains_numeric_lengths_of_one_revision_without_following_edits_or_undo() {
    let input = "é\r\n\r漢🙂\ntail\r\n";
    let mut disk = vec![0xff, 0xfe];
    disk.extend(input.encode_utf16().flat_map(u16::to_le_bytes));
    let mut document = Document::from_bytes(&disk).unwrap();
    let old = document.line_lengths();
    assert_eq!(old.line_count(), 5);
    assert_eq!(old.len_bytes(), "é\n\n漢🙂\ntail\n".len() as u64);
    assert_eq!(
        (0..=old.line_count())
            .map(|r| old.row_bytes(r))
            .collect::<Vec<_>>(),
        [Some(2), Some(0), Some(7), Some(4), Some(0), None],
    );
    document.replace(0..2, "abcd").unwrap();
    let new = document.line_lengths();
    assert_eq!(old.row_bytes(0), Some(2));
    assert_eq!(new.row_bytes(0), Some(4));
    assert!(document.undo());
    assert_eq!(document.line_lengths().row_bytes(0), Some(2));
    assert_eq!(new.row_bytes(0), Some(4));
    assert_eq!(document.to_bytes().unwrap(), disk);
}

#[test]
fn a_huge_line_does_not_need_a_text_allocation_in_the_view() {
    let document = Document::from_bytes(&[b'x'; 65_537]).unwrap();
    let lengths = document.line_lengths();
    assert_eq!(lengths.row_bytes(0), Some(65_537));
    assert_eq!(lengths.row_bytes(1), None);
    let empty = Document::untitled().line_lengths();
    assert_eq!(empty.row_bytes(0), Some(0));
    assert_eq!(empty.row_bytes(u64::MAX), None);
}
