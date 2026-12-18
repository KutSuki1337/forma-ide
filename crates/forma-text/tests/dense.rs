//! Invoked only by dense_acceptance.py on its newly-generated fixture.
//! Every mutable test action is confined to the harness's temporary directory.
use forma_text::PagedDocument;
use std::{env, fs, path::Path, sync::atomic::AtomicBool};
const SIZE: u64 = 10 * 1024 * 1024 * 1024;
const REPLACE: &[u8] = "Forma→中🙂\0".as_bytes();

#[test]
#[ignore = "run via tests/dense_acceptance.py, which creates and cleans up a real 10 GiB fixture"]
fn dense_session_insert_delete_undo_redo_save_reopen() {
    // All ignored tests can also be run in a plain cargo invocation (without
    // enabling the expensive dense acceptance); do not touch any user file.
    let Some(dir) = env::var_os("FORMA_DENSE_FIXTURE_DIR") else {
        eprintln!("no dense fixture selected; run dense_acceptance.py for this gate");
        return;
    };
    let dir = Path::new(&dir);
    assert!(dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("forma-dense-e2e-"));
    let path = dir.join("generated-10g.bin");
    assert!(fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(
        fs::read(dir.join(".owned-fixture")).unwrap(),
        b"Forma dense acceptance fixture v1\n"
    );
    let mut doc = PagedDocument::open(&path).unwrap();
    let middle = SIZE / 2 - 8;
    let previous = doc.read_window(middle, 17).unwrap();
    assert_eq!(doc.len_bytes(), SIZE);
    assert_eq!(doc.read_window(0, 14).unwrap(), b"FORMA-BEGIN-v1");
    assert_eq!(doc.read_window(SIZE - 13, 13).unwrap(), b"FORMA-TAIL-v1");
    doc.replace(middle..middle + 17, REPLACE).unwrap();
    assert_eq!(doc.read_window(middle, REPLACE.len()).unwrap(), REPLACE);
    assert!(doc.undo());
    assert_eq!(doc.read_window(middle, 17).unwrap(), previous);
    assert!(doc.redo());
    let cancel = AtomicBool::new(false);
    assert_eq!(
        doc.find(REPLACE, middle - 8, &cancel).unwrap(),
        Some(middle)
    );
    doc.save(&cancel).unwrap();
    assert!(!doc.is_dirty());
    assert!(doc.undo());
    assert!(doc.is_dirty());
    assert_eq!(doc.read_window(middle, 17).unwrap(), previous);
    assert!(doc.redo());
    assert!(!doc.is_dirty());
    drop(doc);
    let reopened = PagedDocument::open(&path).unwrap();
    assert_eq!(reopened.len_bytes(), SIZE - 17 + REPLACE.len() as u64);
    assert_eq!(
        reopened.read_window(middle, REPLACE.len()).unwrap(),
        REPLACE
    );
}
