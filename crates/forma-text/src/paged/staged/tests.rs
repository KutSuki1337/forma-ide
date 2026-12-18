use super::*;
use std::{
    fs::{self, OpenOptions},
    io::{Seek, SeekFrom},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        for _ in 0..50 {
            let path = std::env::temp_dir().join(format!(
                "forma-stage-core-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            if let Ok(()) = fs::create_dir(&path) {
                return Self(path);
            }
        }
        panic!("no private synthetic test directory");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn source_truncation_after_trial_edit_before_return_rejects_the_candidate() {
    let dir = Fixture::new();
    let path = dir.0.join("binary");
    fs::write(&path, [10, 20, 30, 40]).unwrap();
    let doc = PagedDocument::open(&path).unwrap();
    let stable = Arc::clone(&doc.current);

    let result = doc.staged_candidate(|trial| {
        trial.replace(1..2, &[50])?;
        assert_eq!(trial.read_window(0, 4)?, [10, 50, 30, 40]);
        // A separate writer commits a change after the candidate was valid
        // but before its final source validation.
        OpenOptions::new().write(true).open(&path)?.set_len(1)?;
        Ok(())
    });
    assert!(matches!(result, Err(Error::ExternallyChanged(_))));
    assert!(Arc::ptr_eq(&stable, &doc.current));
    assert!(doc.past.is_empty() && doc.future.is_empty());
    assert_eq!(fs::read(path).unwrap(), [10]);
}

#[test]
fn staged_positional_reads_do_not_move_the_original_file_cursor() {
    let dir = Fixture::new();
    let path = dir.0.join("binary");
    fs::write(&path, [8, 6, 4, 2, 0, 1, 3, 5]).unwrap();
    let doc = PagedDocument::open(&path).unwrap();
    let mut origin = &doc.base;
    origin.seek(SeekFrom::Start(5)).unwrap();
    let StagedByteEdit::Changed(trial) = doc.stage_replace_byte(1, 6, 91).unwrap() else {
        panic!("valid byte edit was not staged");
    };
    #[cfg(windows)]
    {
        // Windows seek_read may advance the cursor it uses. A distinct file
        // object is required; a DuplicateHandle implementation would fail
        // the cursor check even before the positioned reads.
        let mut candidate = &trial.base;
        candidate.seek(SeekFrom::Start(7)).unwrap();
        assert_eq!(origin.stream_position().unwrap(), 5);
    }
    assert_eq!(trial.read_window(0, 4).unwrap(), [8, 91, 4, 2]);
    assert_eq!(origin.stream_position().unwrap(), 5);
    #[cfg(unix)]
    {
        assert_eq!(doc.read_window(1, 4).unwrap(), [6, 4, 2, 0]);
        assert_eq!(origin.stream_position().unwrap(), 5);
    }
    assert_eq!(fs::read(path).unwrap(), [8, 6, 4, 2, 0, 1, 3, 5]);
}
