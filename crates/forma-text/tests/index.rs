use forma_text::{Error, PagedDocument};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
static SEQ: AtomicU64 = AtomicU64::new(0);
struct Fixture {
    dir: PathBuf,
    path: PathBuf,
}
impl Fixture {
    fn with(data: &[u8]) -> Self {
        loop {
            let dir = std::env::temp_dir().join(format!(
                "forma-lines-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            if let Err(e) = fs::create_dir(&dir) {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    continue;
                }
                panic!("{e}");
            }
            let path = dir.join("fixture");
            fs::write(&path, data).unwrap();
            return Self { dir, path };
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
fn starts(bytes: &[u8]) -> Vec<u64> {
    let mut at = 0;
    let mut result = vec![0];
    while at < bytes.len() {
        match bytes[at] {
            b'\r' => {
                at += 1;
                if at < bytes.len() && bytes[at] == b'\n' {
                    at += 1;
                }
                result.push(at as u64);
            }
            b'\n' => {
                at += 1;
                result.push(at as u64);
            }
            _ => at += 1,
        }
    }
    result
}

#[test]
fn mixed_eol_prompt_first_window_budgeted_map_seams_and_stale_revisions() {
    let bytes = b"A\r\n\nB\rZ\n\r";
    let f = Fixture::with(bytes);
    let mut d = PagedDocument::open(&f.path).unwrap();
    let mut index = d.new_line_index();
    let cancel = AtomicBool::new(false);
    assert_eq!(index.scanned_bytes(), 0);
    assert_eq!(d.read_window(0, 4).unwrap(), b"A\r\n\n");
    assert_eq!(d.index_next(&mut index, 2, &cancel).unwrap(), 2);
    assert!(!index.is_complete());
    assert_eq!(index.known_line_count(), 1);
    assert_eq!(d.indexed_position(&index, 2, &cancel).unwrap(), None); // ambiguous trailing CR
    assert_eq!(d.indexed_position(&index, 3, &cancel).unwrap(), None);
    cancel.store(true, Ordering::Relaxed);
    assert!(matches!(
        d.index_next(&mut index, 90, &cancel),
        Err(Error::Cancelled)
    ));
    assert_eq!(index.scanned_bytes(), 2);
    cancel.store(false, Ordering::Relaxed);
    for _ in 2..bytes.len() {
        assert_eq!(d.index_next(&mut index, 1, &cancel).unwrap(), 1);
    }
    let expected = starts(bytes);
    assert_eq!(index.known_line_count(), expected.len() as u64);
    assert!(index.is_complete());
    for (row, &at) in expected.iter().enumerate() {
        assert_eq!(
            d.indexed_line_start(&index, row as u64, &cancel).unwrap(),
            Some(at)
        );
    }
    for offset in 0..=bytes.len() as u64 {
        let row = expected.partition_point(|&s| s <= offset) - 1;
        assert_eq!(
            d.indexed_position(&index, offset, &cancel).unwrap(),
            Some((row as u64, offset - expected[row]))
        );
    }
    d.replace(0..0, b"!").unwrap();
    assert!(matches!(
        d.indexed_line_start(&index, 0, &cancel),
        Err(Error::StaleIndex)
    ));
    assert!(d.undo());
    assert_eq!(d.indexed_line_start(&index, 1, &cancel).unwrap(), Some(3));
}

#[test]
fn long_physical_lines_checkpoint_lookup_does_not_store_every_line() {
    let mut bytes = vec![b'a'; 12 * 1024 * 1024];
    // Multiple rows before and after each sparse 4 MiB checkpoint, plus a
    // CRLF itself split by the checkpoint and by incremental reads.
    for i in (0..bytes.len() - 10).step_by(8003) {
        bytes[i..i + 3].copy_from_slice(b"\n\r\n");
    }
    for p in [4 * 1024 * 1024, 8 * 1024 * 1024] {
        bytes[p - 1..p + 1].copy_from_slice(b"\r\n");
    }
    let f = Fixture::with(&bytes);
    let d = PagedDocument::open(&f.path).unwrap();
    let cancel = AtomicBool::new(false);
    let mut i = d.new_line_index();
    while !i.is_complete() {
        assert!(d.index_next(&mut i, 1_499_999, &cancel).unwrap() <= 1_499_999);
    }
    let flat = starts(&bytes);
    assert_eq!(i.known_line_count(), flat.len() as u64);
    assert_eq!(i.checkpoint_count(), 4);
    for row in [0, 1, 27, flat.len() / 2, flat.len() - 7, flat.len() - 1] {
        assert_eq!(
            d.indexed_line_start(&i, row as u64, &cancel).unwrap(),
            Some(flat[row])
        );
    }
    for off in [
        1,
        65_536,
        4 * 1024 * 1024,
        8 * 1024 * 1024 + 1,
        bytes.len() as u64,
    ] {
        let row = flat.partition_point(|&pos| pos <= off) - 1;
        assert_eq!(
            d.indexed_position(&i, off, &cancel).unwrap(),
            Some((row as u64, off - flat[row]))
        );
    }
}

#[test]
fn empty_and_trailing_cr_terminate_with_correct_last_row() {
    let cancel = AtomicBool::new(false);
    for raw in [&b""[..], b"\r", b"\r\n", b"\r\r", b"\n\r"] {
        let f = Fixture::with(raw);
        let d = PagedDocument::open(&f.path).unwrap();
        let mut i = d.new_line_index();
        d.index_next(&mut i, u64::MAX, &cancel).unwrap();
        assert!(i.is_complete());
        let oracle = starts(raw);
        assert_eq!(i.known_line_count(), oracle.len() as u64);
        assert_eq!(
            d.indexed_line_start(&i, oracle.len() as u64 - 1, &cancel)
                .unwrap(),
            oracle.last().copied()
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "opt-in 101 GiB sparse line map: requires efficient filesystem hole reporting"]
fn index_huge_sparse_line_and_seek_middle_and_end() {
    use std::io::{Seek, SeekFrom, Write};
    let size = 101u64 * 1024 * 1024 * 1024 + 9;
    let f = Fixture::with(b"A\r\n");
    let mid = size / 2;
    {
        let mut file = fs::OpenOptions::new().write(true).open(&f.path).unwrap();
        file.set_len(size).unwrap();
        file.seek(SeekFrom::Start(mid)).unwrap();
        file.write_all(b"\r\nM").unwrap();
        file.seek(SeekFrom::Start(size - 4)).unwrap();
        file.write_all(b"E\nZ\r").unwrap();
    }
    let doc = PagedDocument::open(&f.path).unwrap();
    let mut i = doc.new_line_index();
    let cancel = AtomicBool::new(false);
    assert_eq!(doc.read_window(mid, 3).unwrap(), b"\r\nM");
    assert_eq!(i.scanned_bytes(), 0);
    doc.index_next(&mut i, u64::MAX, &cancel).unwrap();
    assert!(i.is_complete());
    assert_eq!(i.known_line_count(), 5);
    assert!(i.checkpoint_count() <= 65_537);
    for (r, byte) in [0, 3, mid + 2, size - 2, size].into_iter().enumerate() {
        assert_eq!(
            doc.indexed_line_start(&i, r as u64, &cancel).unwrap(),
            Some(byte)
        );
    }
    assert_eq!(
        doc.indexed_position(&i, mid - 3, &cancel).unwrap(),
        Some((1, mid - 6))
    );
    println!(
        "{} logical bytes indexed; {} sparse anchors",
        i.total_bytes(),
        i.checkpoint_count()
    );
}
