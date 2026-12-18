use forma_text::{Error, PagedDocument, MAX_WINDOW_BYTES};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
const GIB: u64 = 1024 * 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        loop {
            let path = std::env::temp_dir().join(format!(
                "forma-paged-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("temporary test folder: {e}"),
            }
        }
    }
    fn join(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn write_at(f: &mut File, at: u64, data: &[u8]) {
    f.seek(SeekFrom::Start(at)).unwrap();
    f.write_all(data).unwrap();
}

#[test]
#[cfg_attr(not(unix), ignore = "requires a genuinely sparse temporary filesystem")]
fn more_than_four_gib_first_read_is_a_window_not_the_file() {
    let dir = Fixture::new();
    let path = dir.join("sparse");
    let offset = 5 * GIB + 997;
    let mut f = File::create(&path).unwrap();
    write_at(&mut f, offset, "🌐\r\n".as_bytes());
    drop(f);
    let doc = PagedDocument::open(&path).unwrap();
    assert_eq!(doc.len_bytes(), offset + 6);
    assert_eq!(
        doc.read_window(offset - 1, 8).unwrap(),
        b"\x00\xf0\x9f\x8c\x90\r\n"
    );
    let w = doc.utf8_window(offset + 1, 1).unwrap();
    assert_eq!(
        (w.start, w.end, w.text.as_str()),
        (offset, offset + 4, "🌐")
    );
    assert!(matches!(
        doc.read_window(0, MAX_WINDOW_BYTES + 1),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        doc.read_window(doc.len_bytes() + 1, 1),
        Err(Error::InvalidByteRange { .. })
    ));
    assert!(doc.read_window(doc.len_bytes(), 8).unwrap().is_empty());
}

#[test]
fn strict_utf8_windows_on_page_seams_invalid_data_is_not_replaced() {
    let dir = Fixture::new();
    let path = dir.join("boundary");
    let mut f = File::create(&path).unwrap();
    let boundary = 65536u64;
    write_at(&mut f, boundary - 2, "x雪🎈y".as_bytes());
    drop(f);
    let d = PagedDocument::open(&path).unwrap();
    let w = d.utf8_window(boundary, 4).unwrap();
    assert_eq!(
        (w.start, w.end, w.text.as_str()),
        (boundary - 1, boundary + 6, "雪🎈")
    );
    let bad = dir.join("invalid");
    fs::write(&bad, b"\xe2\x80\xff").unwrap();
    let d = PagedDocument::open(&bad).unwrap();
    assert!(matches!(
        d.utf8_window(1, 1),
        Err(Error::InvalidEncoding { .. })
    ));
    assert_eq!(d.read_window(0, 4).unwrap(), b"\xe2\x80\xff");
}

#[test]
fn paged_search_across_io_and_edit_seams_and_repeated_prefixes() {
    let dir = Fixture::new();
    let path = dir.join("dense");
    let mut flat = vec![b'a'; 3 * 65536 + 100];
    flat[65534..65540].copy_from_slice(b"abaabb");
    fs::write(&path, &flat).unwrap();
    let mut d = PagedDocument::open(&path).unwrap();
    let cancel = AtomicBool::new(false);
    assert_eq!(d.find(b"abaabb", 0, &cancel).unwrap(), Some(65534));
    assert_eq!(d.find(b"aaaaab", 0, &cancel).unwrap(), Some(65530));
    d.replace(65536..65538, b"FOO").unwrap();
    assert_eq!(d.find(b"bFOObb", 0, &cancel).unwrap(), Some(65535));
    assert!(d.undo());
    assert_eq!(d.find(b"bFOObb", 0, &cancel).unwrap(), None);
    assert!(d.redo());
    assert_eq!(d.find(b"bFOObb", 65535, &cancel).unwrap(), Some(65535));
    assert_eq!(d.find(b"bFOObb", 65536, &cancel).unwrap(), None);
    assert_eq!(fs::read(path).unwrap(), flat);
    assert!(matches!(d.find(b"", 0, &cancel), Err(Error::Limit(_))));
}

#[test]
fn cancellation_external_truncation_and_no_clobber() {
    let dir = Fixture::new();
    let src = dir.join("src");
    let copy = dir.join("copy");
    fs::write(&src, "abcdef").unwrap();
    let mut d = PagedDocument::open(&src).unwrap();
    d.replace(2..3, b"123").unwrap();
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        d.export_new(&copy, &cancel),
        Err(Error::Cancelled)
    ));
    assert!(matches!(d.find(b"a", 0, &cancel), Err(Error::Cancelled)));
    assert!(matches!(d.save(&cancel), Err(Error::Cancelled)));
    assert!(d.is_dirty());
    assert!(!copy.exists());
    assert_eq!(fs::read(&src).unwrap(), b"abcdef");
    cancel.store(false, Ordering::Relaxed);
    fs::write(&copy, "old").unwrap();
    assert!(matches!(
        d.export_new(&copy, &cancel),
        Err(Error::WouldOverwrite(_))
    ));
    assert_eq!(fs::read(&copy).unwrap(), b"old");
    OpenOptions::new()
        .write(true)
        .open(&src)
        .unwrap()
        .set_len(1)
        .unwrap();
    assert!(matches!(
        d.read_window(0, 2),
        Err(Error::ExternallyChanged(_))
    ));
    assert!(matches!(d.save(&cancel), Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(&src).unwrap(), b"a");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
}

#[test]
fn randomized_binary_edits_search_undo_export_save_reopen_match_full_dense_oracle() {
    let dir = Fixture::new();
    let src = dir.join("dense");
    let export = dir.join("copy");
    let mut flat = (0..524288).map(|i| (i % 251) as u8).collect::<Vec<_>>();
    let original = flat.clone();
    fs::write(&src, &flat).unwrap();
    let mut d = PagedDocument::open(&src).unwrap();
    let cancel = AtomicBool::new(false);
    let mut state = 23647u64;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        state >> 32
    };
    for i in 0..180 {
        let start = next() as usize % (flat.len() + 1);
        let stop = (start + next() as usize % 24).min(flat.len());
        let add = (0..next() % 15).map(|_| next() as u8).collect::<Vec<_>>();
        let before = if i % 17 == 0 {
            Some(flat.clone())
        } else {
            None
        };
        d.replace(start as u64..stop as u64, &add).unwrap();
        flat.splice(start..stop, add);
        if let Some(old) = before {
            if flat != old {
                assert!(d.undo());
                assert_eq!(d.read_window(0, old.len()).unwrap(), old);
                assert!(d.redo());
                assert_eq!(d.read_window(0, flat.len()).unwrap(), flat);
            }
        }
    }
    d.export_new(&export, &cancel).unwrap();
    assert_eq!(fs::read(&src).unwrap(), original);
    assert_eq!(fs::read(&export).unwrap(), flat);
    for _ in 0..30 {
        let at = next() as usize % (flat.len() - 20);
        let needle = &flat[at..at + 13];
        let start = at.saturating_sub(400);
        let found = flat[start..]
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap();
        assert_eq!(
            d.find(needle, start as u64, &cancel).unwrap(),
            Some((start + found) as u64)
        );
    }
    d.save(&cancel).unwrap();
    assert!(!d.is_dirty());
    assert_eq!(fs::read(&src).unwrap(), flat);
    assert_eq!(
        PagedDocument::open(&src)
            .unwrap()
            .read_window(0, flat.len())
            .unwrap(),
        flat
    );
    assert!(d.undo());
    assert!(d.is_dirty());
    assert!(d.redo());
    assert!(!d.is_dirty());
    d.replace(0..0, b"!").unwrap();
    d.save(&cancel).unwrap();
    flat.insert(0, b'!');
    assert_eq!(fs::read(src).unwrap(), flat);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod sparse_oracle {
    use super::*;
    use rustix::fs::{seek, SeekFrom as From};
    use rustix::io::Errno;
    use std::collections::BTreeMap;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    /// A sparse-aware independent oracle: holes are kernel-defined zeros,
    /// read EVERY byte of EVERY reported data extent, not only sample windows.
    /// No Forma implementation, piece list, search or export is used here.
    fn nonzero_bytes(path: &Path, len: u64) -> BTreeMap<u64, u8> {
        let mut f = File::open(path).unwrap();
        assert_eq!(f.metadata().unwrap().len(), len);
        assert!(
            f.metadata().unwrap().blocks() * 512 < 4 * 1024 * 1024,
            "sparse fixture unexpectedly dense"
        );
        let mut got = BTreeMap::new();
        let mut pos = 0;
        let mut buf = [0u8; 8192];
        while pos < len {
            let start = match seek(&f, From::Data(pos)) {
                Ok(n) => n,
                Err(Errno::NXIO) => break,
                Err(e) => panic!("sparse stress requires real SEEK_DATA/HOLE: {e:?}"),
            };
            let end = seek(&f, From::Hole(start)).unwrap().min(len);
            assert!(start < end && start >= pos);
            assert!(
                end - start < 16 * 1024 * 1024,
                "kernel lacks real hole reporting; skip opt-in test on this FS"
            );
            f.seek(SeekFrom::Start(start)).unwrap();
            let mut cursor = start;
            while cursor < end {
                let read = ((end - cursor) as usize).min(buf.len());
                f.read_exact(&mut buf[..read]).unwrap();
                for (i, &b) in buf[..read].iter().enumerate() {
                    if b != 0 {
                        got.insert(cursor + i as u64, b);
                    }
                }
                cursor += read as u64;
            }
            pos = end;
        }
        got
    }
    fn replace_oracle(
        src: BTreeMap<u64, u8>,
        start: u64,
        end: u64,
        with: &[u8],
    ) -> BTreeMap<u64, u8> {
        let mut output = BTreeMap::new();
        for (i, b) in src {
            if i < start {
                output.insert(i, b);
            } else if i >= end {
                output.insert(i - (end - start) + with.len() as u64, b);
            }
        }
        for (i, &b) in with.iter().enumerate() {
            if b != 0 {
                output.insert(start + i as u64, b);
            }
        }
        output
    }
    #[test]
    #[ignore = "opt-in 10, 100 and 101 GiB sparse fixtures; requires real SEEK_DATA / SEEK_HOLE"]
    fn sparse_10_100_101_gib_edit_undo_search_export_replace_reopen() {
        let dir = Fixture::new();
        let cancel = AtomicBool::new(false);
        for size in [10 * GIB, 100 * GIB, 101 * GIB + 17] {
            let path = dir.join(&format!("base-{size}"));
            let output = dir.join(&format!("copy-{size}"));
            let m = size / 2;
            let mut f = File::create(&path).unwrap();
            f.set_len(size).unwrap();
            for (p, s) in [
                (0, &b"start"[..]),
                (65534, b"SPLIT"),
                (m - 1, "x雪y".as_bytes()),
                (size - 4, b"ENDS"),
            ] {
                write_at(&mut f, p, s);
            }
            f.sync_all().unwrap();
            drop(f);
            let original = nonzero_bytes(&path, size);
            let mut doc = PagedDocument::open(&path).unwrap();
            assert_eq!(doc.read_window(0, 5).unwrap(), b"start");
            assert_eq!(doc.read_window(size - 4, 9).unwrap(), b"ENDS");
            assert_eq!(doc.utf8_window(m + 1, 1).unwrap().text, "雪");
            assert_eq!(doc.find(b"\0\0SPLIT", 0, &cancel).unwrap(), Some(65532));
            assert_eq!(doc.find(b"\0\0\0ENDS", m, &cancel).unwrap(), Some(size - 7));
            assert_eq!(doc.find(b"x\0\0\0", m, &cancel).unwrap(), None);
            doc.replace(m..m + 3, b"many BYTES").unwrap();
            let mut expected = replace_oracle(original.clone(), m, m + 3, b"many BYTES");
            doc.replace(2..4, b"").unwrap();
            expected = replace_oracle(expected, 2, 4, b"");
            doc.replace(65532..65532, b"!").unwrap();
            expected = replace_oracle(expected, 65532, 65532, b"!");
            let new_len = size + 7 - 2 + 1;
            assert_eq!(doc.len_bytes(), new_len);
            assert_eq!(doc.find(b"!SPLIT", 0, &cancel).unwrap(), Some(65532));
            assert!(doc.undo());
            assert_eq!(doc.find(b"!SPLIT", 0, &cancel).unwrap(), None);
            assert!(doc.redo());
            doc.export_new(&output, &cancel).unwrap();
            assert_eq!(nonzero_bytes(&path, size), original);
            assert_eq!(nonzero_bytes(&output, new_len), expected);
            doc.save(&cancel).unwrap();
            assert!(!doc.is_dirty());
            drop(doc);
            let reopened = PagedDocument::open(&path).unwrap();
            assert_eq!(
                reopened.find(b"xmany BYTESy", m - 20, &cancel).unwrap(),
                Some(m - 2)
            );
            assert_eq!(nonzero_bytes(&path, new_len), expected);
            println!("{size} logical bytes, sparse kernel extents fully compared; {} / {} physical blocks after save/export",fs::metadata(&path).unwrap().blocks(),fs::metadata(&output).unwrap().blocks());
        }
    }
}

#[test]
fn cancel_or_source_mutation_during_stream_does_not_publish_temp() {
    let dir = Fixture::new();
    let path = dir.join("src");
    let dest = dir.join("copy");
    let bytes = vec![42; 900_000];
    fs::write(&path, &bytes).unwrap();
    let mut doc = PagedDocument::open(&path).unwrap();
    doc.replace(0..0, b"!").unwrap();
    let cancel = AtomicBool::new(false);
    let mut observed = 0;
    let err = doc
        .export_new_with_progress(&dest, &cancel, |done, total| {
            assert_eq!(total, 900_001);
            assert!(done >= observed);
            observed = done;
            if done >= 65536 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert!(!dest.exists());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    cancel.store(false, Ordering::Relaxed);
    let mut changed = false;
    let err = doc
        .save_with_progress(&cancel, |done, _| {
            if done > 0 && !changed {
                changed = true;
                fs::write(&path, b"external!").unwrap();
            }
        })
        .unwrap_err();
    assert!(matches!(err, Error::ExternallyChanged(_)));
    assert!(doc.is_dirty());
    assert_eq!(fs::read(&path).unwrap(), b"external!");
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn cancel_search_after_first_dense_block() {
    let dir = Fixture::new();
    let path = dir.join("src");
    fs::write(&path, vec![42; 500_000]).unwrap();
    let doc = PagedDocument::open(&path).unwrap();
    let cancel = AtomicBool::new(false);
    let mut last = 0;
    let err = doc
        .find_with_progress(b"not present", 100, &cancel, |done, total| {
            assert_eq!(total, 499_900);
            assert!(done >= last);
            last = done;
            cancel.store(true, Ordering::Relaxed);
        })
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert!(last > 0 && last < 499_900);
}

#[test]
fn own_replacement_is_accepted_but_a_different_same_time_file_is_not() {
    let tmp = Fixture::new();
    let path = tmp.join("data");
    let other = tmp.join("other");
    fs::write(&path, b"abcde").unwrap();
    let mut doc = PagedDocument::open(&path).unwrap();
    let cancel = AtomicBool::new(false);
    for expected in [b"12345", b"bcdef"] {
        doc.replace(0..5, expected).unwrap();
        doc.save(&cancel).unwrap();
        assert_eq!(doc.read_window(0, 5).unwrap(), expected);
        assert!(doc.undo());
        assert!(doc.redo());
        assert!(!doc.is_dirty());
    }
    doc.replace(0..1, b"!").unwrap();
    let stamp = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&other, b"other").unwrap();
    // Set time using a *separate* handle after the writing handle closes.
    // The test must actually equalize the timestamps, not only request it.
    let clock = OpenOptions::new().write(true).open(&other).unwrap();
    clock.set_modified(stamp).unwrap();
    drop(clock);
    fs::rename(&other, &path).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp);
    assert!(matches!(
        doc.save(&cancel),
        Err(Error::ExternallyChanged(_))
    ));
    assert_eq!(fs::read(path).unwrap(), b"other");
}
