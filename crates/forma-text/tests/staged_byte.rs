#![cfg(any(unix, windows))]

use forma_text::{Error, PagedDocument, StagedByteEdit};
use std::{
    fs::{self, OpenOptions},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..50 {
            let path = std::env::temp_dir().join(format!(
                "forma-stage-byte-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            if fs::create_dir(&path).is_ok() {
                return Self(path);
            }
        }
        panic!("no private synthetic test directory");
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn changed(
    document: &PagedDocument,
    address: usize,
    expected: u8,
    replacement: u8,
) -> Arc<PagedDocument> {
    match document
        .stage_replace_byte(address as u64, expected, replacement)
        .unwrap()
    {
        StagedByteEdit::Changed(edited) => edited,
        other => panic!("missing staged transaction: {other:?}"),
    }
}

#[test]
fn detached_edits_and_replay_match_an_independent_flat_oracle_across_seams() {
    let dir = Scratch::new();
    let path = dir.0.join("original.bin");
    let source = (0u32..131_119)
        .map(|n| (n.wrapping_mul(3_145_729).rotate_left(5) ^ (n / 7)) as u8)
        .collect::<Vec<_>>();
    fs::write(&path, &source).unwrap();
    let original = PagedDocument::open(&path).unwrap();
    let (a, b) = (8191, 65_536);

    let one = changed(&original, a, source[a], source[a] ^ 0xD6);
    let mut oracle1 = source.clone();
    oracle1[a] ^= 0xD6;
    let two = changed(&one, b, oracle1[b], oracle1[b] ^ 0x7B);
    let mut oracle2 = oracle1.clone();
    oracle2[b] ^= 0x7B;

    // Retain and read several independently valid branches side-by-side,
    // including windows crossing both the cache and streaming block seams.
    let undone = two.stage_undo().unwrap().unwrap();
    let base_again = undone.stage_undo().unwrap().unwrap();
    let redone = undone.stage_redo().unwrap().unwrap();
    assert!(two.stage_redo().unwrap().is_none());
    assert!(redone.stage_redo().unwrap().is_none());
    assert!(!original.is_dirty() && !base_again.is_dirty());
    assert!(one.is_dirty() && two.is_dirty() && undone.is_dirty() && redone.is_dirty());
    std::thread::scope(|s| {
        for (doc, expected) in [
            (&original, &source),
            (one.as_ref(), &oracle1),
            (two.as_ref(), &oracle2),
            (undone.as_ref(), &oracle1),
            (base_again.as_ref(), &source),
            (redone.as_ref(), &oracle2),
        ] {
            s.spawn(move || {
                assert_eq!(doc.len_bytes(), expected.len() as u64);
                for step in 0..64 {
                    let pos = if step % 2 == 0 { a - step } else { b - step };
                    assert_eq!(
                        doc.read_window(pos as u64, 317).unwrap(),
                        expected[pos..pos + 317]
                    );
                }
                assert_eq!(doc.read_window(0, expected.len()).unwrap(), *expected);
            });
        }
    });
    let clone = PagedDocument::open(&path).unwrap();
    assert_eq!(clone.read_window(0, source.len()).unwrap(), source);
    assert_eq!(fs::read(path).unwrap(), source);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn no_op_mismatch_and_invalid_offset_do_not_create_a_step_or_clear_redo() {
    let dir = Scratch::new();
    let path = dir.0.join("plain.bin");
    let source = [0x00, 0x42, 0xED, 0xFB];
    fs::write(&path, source).unwrap();
    let original = PagedDocument::open(&path).unwrap();
    assert!(original.stage_undo().unwrap().is_none());
    assert!(original.stage_redo().unwrap().is_none());

    let edit = changed(&original, 1, 0x42, 0x1C);
    let undone = edit.stage_undo().unwrap().unwrap();
    assert!(matches!(
        undone.stage_replace_byte(1, 0x42, 0x42),
        Ok(StagedByteEdit::Unchanged)
    ));
    // A proposed replacement equal to the current byte still fails when the
    // caller's observed byte is wrong.
    assert!(matches!(
        undone.stage_replace_byte(1, 0x1C, 0x42),
        Ok(StagedByteEdit::ExpectedMismatch { actual: 0x42 })
    ));
    assert!(matches!(
        undone.stage_replace_byte(1, 0x1C, 0x60),
        Ok(StagedByteEdit::ExpectedMismatch { actual: 0x42 })
    ));
    for at in [source.len() as u64, u64::MAX] {
        assert!(matches!(
            undone.stage_replace_byte(at, 0, 0),
            Err(Error::InvalidByteRange { start, .. }) if start == at
        ));
    }
    assert!(undone.stage_undo().unwrap().is_none());
    let redone = undone.stage_redo().unwrap().unwrap();
    assert_eq!(redone.read_window(0, 4).unwrap(), [0, 0x1C, 0xED, 0xFB]);
    let other = changed(&undone, 2, 0xED, 0x30);
    assert!(other.stage_redo().unwrap().is_none());
    assert!(undone.stage_redo().unwrap().is_some());
    assert_eq!(fs::read(path).unwrap(), source);
}

#[test]
fn staged_history_remains_bounded_and_each_activation_is_one_transaction() {
    let dir = Scratch::new();
    let path = dir.0.join("history.bin");
    fs::write(&path, [0, 0xB7]).unwrap();
    let mut current = Arc::new(PagedDocument::open(&path).unwrap());
    for value in 1..=68 {
        current = changed(&current, 0, value - 1, value);
    }
    assert!(current.is_dirty());
    // Four revisions have fallen out of the existing 64-step history.
    for expected in (4..68).rev() {
        let prior = current.stage_undo().unwrap().unwrap();
        assert_eq!(prior.read_window(0, 2).unwrap(), [expected, 0xB7]);
        current = prior;
    }
    assert!(current.stage_undo().unwrap().is_none());
    for expected in 5..=68 {
        let next = current.stage_redo().unwrap().unwrap();
        assert_eq!(next.read_window(0, 2).unwrap(), [expected, 0xB7]);
        current = next;
    }
    assert!(current.stage_redo().unwrap().is_none());
    assert_eq!(fs::read(path).unwrap(), [0, 0xB7]);
}

#[test]
fn different_named_file_with_same_size_mtime_and_selected_byte_is_stale() {
    let dir = Scratch::new();
    let source = dir.0.join("source");
    let replacement = dir.0.join("other");
    fs::write(&source, b"old!").unwrap();
    let doc = PagedDocument::open(&source).unwrap();
    let edited = changed(&doc, 1, b'l', b'Z');
    let undone = edited.stage_undo().unwrap().unwrap();
    fs::write(&replacement, b"olu?").unwrap();
    let mtime = fs::metadata(&source).unwrap().modified().unwrap();
    {
        let clock = OpenOptions::new().write(true).open(&replacement).unwrap();
        clock.set_modified(mtime).unwrap();
    }
    fs::rename(&replacement, &source).unwrap();
    assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), mtime);
    assert_eq!(fs::metadata(&source).unwrap().len(), doc.len_bytes());
    assert!(matches!(
        doc.stage_replace_byte(1, b'l', b'l'),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(
        edited.stage_undo(),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(
        undone.stage_redo(),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(doc.stage_undo(), Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(source).unwrap(), b"olu?");
}

#[test]
fn truncation_prevents_edits_and_replay_even_before_the_new_end() {
    let dir = Scratch::new();
    let path = dir.0.join("truncated");
    fs::write(&path, [1, 2, 3, 4]).unwrap();
    let doc = PagedDocument::open(&path).unwrap();
    let edited = changed(&doc, 1, 2, 10);
    let undone = edited.stage_undo().unwrap().unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(1)
        .unwrap();
    assert!(matches!(
        doc.stage_replace_byte(0, 1, 20),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(
        edited.stage_undo(),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(
        undone.stage_redo(),
        Err(Error::ExternallyChanged(_))
    ));
    assert_eq!(fs::read(path).unwrap(), [1]);
}
