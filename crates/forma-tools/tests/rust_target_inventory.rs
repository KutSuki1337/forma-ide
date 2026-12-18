//! Small synthetic metadata fixtures; a separate opt-in test consumes actual
//! locally installed evidence matched to the independent Rustup oracle.

use std::fs;
use std::path::{Path, PathBuf};

use forma_tools::toolchains::{
    rust_targets, RustTargetInventory, RustTargetProblem, RustTargetRow, RustTargetStatus,
};
use tempfile::{tempdir, TempDir};

const HOST: &str = "x86_64-unknown-linux-gnu";
const MISSING: &str = "wasm32-unknown-unknown";

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    rustlib: PathBuf,
    manifest: PathBuf,
    archives: Vec<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let root = temp
            .path()
            .canonicalize()
            .unwrap()
            .join("selected toolchain");
        let rustlib = root.join("lib/rustlib");
        let lib = rustlib.join(HOST).join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(
            rustlib.join("components"),
            format!("rustc-{HOST}\nrust-std-{HOST}\nrust-std-thumbv8m.main-none-eabi\n"),
        )
        .unwrap();
        let manifest = rustlib.join(format!("manifest-rust-std-{HOST}"));
        let mut data = String::new();
        let mut archives = Vec::new();
        for part in ["std", "core", "alloc"] {
            let name = format!("lib{part}-f0123456789abcde.rlib");
            let path = lib.join(&name);
            // Not code nor a compiler: contents must never affect metadata.
            fs::write(&path, b"inert fixture data").unwrap();
            archives.push(path);
            data.push_str(&format!("file:lib/rustlib/{HOST}/lib/{name}\n"));
        }
        fs::write(&manifest, data).unwrap();
        Self {
            _temp: temp,
            root,
            rustlib,
            manifest,
            archives,
        }
    }
}

fn one(root: &Path, target: &str) -> RustTargetStatus {
    let RustTargetInventory::Observed { targets, .. } = rust_targets(root, Some(target)).unwrap()
    else {
        panic!("one target observation expected");
    };
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].triple, target);
    targets[0].status
}

#[test]
fn explicit_target_observations_do_not_write_or_disclose_unsupported_labels() {
    let f = Fixture::new();
    let mut protected = f.archives.clone();
    protected.push(f.manifest.clone());
    protected.push(f.rustlib.join("components"));
    let before: Vec<_> = protected
        .iter()
        .map(|path| {
            (
                fs::read(path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let mut dir_before: Vec<_> = fs::read_dir(&f.rustlib)
        .unwrap()
        .map(|x| x.unwrap().file_name())
        .collect();
    dir_before.sort();
    assert_eq!(one(&f.root, HOST), RustTargetStatus::Present);
    assert_eq!(one(&f.root, MISSING), RustTargetStatus::Absent);
    let all = rust_targets(&f.root, None).unwrap();
    let RustTargetInventory::Observed {
        targets,
        other_declared_targets,
    } = &all
    else {
        panic!("inventory expected");
    };
    assert!(targets.windows(2).all(|a| a[0].triple < a[1].triple));
    assert_eq!(
        targets
            .iter()
            .filter(|row| row.status == RustTargetStatus::Present)
            .count(),
        1
    );
    assert_eq!(*other_declared_targets, 1);
    assert!(!format!("{all:?}").contains("thumbv8m"));
    let rejected = rust_targets(&f.root, Some("synthetic-not-an-accepted-triple")).unwrap();
    assert_eq!(
        rejected,
        RustTargetInventory::NotVerified(RustTargetProblem::UnsupportedTarget)
    );
    assert!(rust_targets("relative profile", None).is_err());
    let mut dir_after: Vec<_> = fs::read_dir(&f.rustlib)
        .unwrap()
        .map(|x| x.unwrap().file_name())
        .collect();
    dir_after.sort();
    assert_eq!(dir_after, dir_before);
    for (path, (bytes, mtime)) in protected.iter().zip(before) {
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
    }
}

#[test]
fn partial_or_orphaned_components_are_not_reported_as_absent_or_present() {
    let f = Fixture::new();
    fs::write(&f.archives[0], []).unwrap();
    assert_eq!(one(&f.root, HOST), RustTargetStatus::NotVerified);
    fs::remove_file(&f.archives[0]).unwrap();
    assert_eq!(one(&f.root, HOST), RustTargetStatus::NotVerified);
    fs::remove_file(&f.manifest).unwrap();
    assert_eq!(one(&f.root, HOST), RustTargetStatus::NotVerified);
    fs::create_dir(f.rustlib.join(MISSING)).unwrap();
    assert_eq!(one(&f.root, MISSING), RustTargetStatus::NotVerified);
    fs::remove_file(f.rustlib.join("components")).unwrap();
    assert_eq!(
        rust_targets(&f.root, None).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::MetadataMissing)
    );
}

#[test]
fn rejects_bounded_malformed_document_without_opening_any_embedded_paths() {
    let f = Fixture::new();
    let original = fs::read_to_string(&f.manifest).unwrap();
    for row in [
        format!("file:lib/rustlib/{HOST}/lib/../../../unreviewed-record"),
        format!("file:lib/rustlib/{HOST}/lib/libstd-1111111111111111.rlib"),
        "file:/outside-selected-toolchain".to_owned(),
    ] {
        fs::write(&f.manifest, format!("{original}{row}\n")).unwrap();
        assert_eq!(
            rust_targets(&f.root, Some(HOST)).unwrap(),
            RustTargetInventory::NotVerified(RustTargetProblem::MetadataUnsupported)
        );
    }
    let too_many_rows = (0..=1024)
        .map(|i| format!("file:lib/rustlib/{HOST}/lib/fixture-{i}\n"))
        .collect::<String>();
    assert!(too_many_rows.len() < 128 * 1024);
    fs::write(&f.manifest, too_many_rows).unwrap();
    assert_eq!(
        rust_targets(&f.root, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::InspectionLimit)
    );
    fs::write(&f.manifest, vec![b'x'; 128 * 1024 + 1]).unwrap();
    assert_eq!(
        rust_targets(&f.root, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::InspectionLimit)
    );
    let too_many = (0..=256)
        .map(|i| format!("fixture-{i}\n"))
        .collect::<String>();
    fs::write(f.rustlib.join("components"), too_many).unwrap();
    assert_eq!(
        rust_targets(&f.root, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::InspectionLimit)
    );
}

#[cfg(unix)]
#[test]
fn refuses_symlinks_and_aliased_document_files() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let base = f.root.parent().unwrap();
    let alias = base.join("toolchain-alias");
    symlink(&f.root, &alias).unwrap();
    assert_eq!(
        rust_targets(&alias, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::PathUnverified)
    );
    let outside = base.join("unselected-metadata");
    fs::rename(&f.manifest, &outside).unwrap();
    symlink(&outside, &f.manifest).unwrap();
    assert_eq!(
        rust_targets(&f.root, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::PathUnverified)
    );
    fs::remove_file(&f.manifest).unwrap();
    fs::hard_link(&outside, &f.manifest).unwrap();
    assert_eq!(
        rust_targets(&f.root, Some(HOST)).unwrap(),
        RustTargetInventory::NotVerified(RustTargetProblem::PathUnverified)
    );
}

#[test]
#[ignore = "supply an explicitly selected local Rustup toolchain and an independent installed set"]
fn actual_installed_rustup_profile_matches_independent_native_target_set() {
    let path = PathBuf::from(std::env::var_os("FORMA_RUST_TARGETS_TEST_TOOLCHAIN").unwrap());
    let native = std::env::var("FORMA_RUST_TARGETS_TEST_INSTALLED").unwrap();
    let mut expected: Vec<_> = native.split(',').collect();
    expected.sort_unstable();
    assert!(!expected.is_empty());
    let RustTargetInventory::Observed {
        targets,
        other_declared_targets,
    } = rust_targets(&path, None).unwrap()
    else {
        panic!("selected installed profile could not be verified");
    };
    let actual: Vec<_> = targets
        .iter()
        .filter_map(|RustTargetRow { triple, status }| {
            assert_ne!(*status, RustTargetStatus::NotVerified);
            (*status == RustTargetStatus::Present).then_some(*triple)
        })
        .collect();
    assert_eq!(other_declared_targets, 0);
    assert_eq!(actual, expected);
}
