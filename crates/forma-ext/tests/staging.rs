use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;
use std::process::Command;

fn make_package(path: &Path) {
    fs::create_dir(path).unwrap();
    fs::create_dir(path.join("payload")).unwrap();
    let data = b"fixture intentionally inert";
    fs::write(path.join("payload/entry.txt"), data).unwrap();
    let m = serde_json::json!({
        "schema": 1,
        "id": "test-provider.example",
        "version": "1.0.0",
        "api": 1,
        "entry": "payload/entry.txt",
        "permissions": ["workspace-read", "ui-commands"],
        "files": {"payload/entry.txt": format!("{:x}", Sha256::digest(data))}
    });
    fs::write(path.join("forma-extension.json"), m.to_string()).unwrap();
}

#[test]
fn cli_stages_only_declared_files_and_never_overwrites() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("source");
    let registry = root.join("registry");
    fs::create_dir(&registry).unwrap();
    make_package(&source);
    fs::write(source.join("unlisted-fixture"), b"do not stage").unwrap();
    let cli = env!("CARGO_BIN_EXE_forma-ext");
    let out = Command::new(cli)
        .arg("stage")
        .arg(&source)
        .arg(&registry)
        .output()
        .unwrap();
    assert!(out.status.success());
    let info: forma_ext::PackageInfo = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(info.id, "test-provider.example");
    assert_eq!(info.files, 1);
    let slot = registry.join(&info.id).join(&info.version);
    assert_eq!(forma_ext::verify(&slot).unwrap(), info);
    assert!(!slot.join("unlisted-fixture").exists());
    let before = fs::read(slot.join("payload/entry.txt")).unwrap();
    assert!(forma_ext::stage(&source, &registry).is_err());
    assert_eq!(fs::read(slot.join("payload/entry.txt")).unwrap(), before);
}

#[test]
fn corruption_and_duplicate_paths_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("source");
    let registry = root.join("registry");
    fs::create_dir(&registry).unwrap();
    make_package(&source);
    fs::write(source.join("payload/entry.txt"), b"not what was verified").unwrap();
    assert!(forma_ext::stage(&source, &registry).is_err());
    assert_eq!(fs::read_dir(registry).unwrap().count(), 0);

    let path = source.join("forma-extension.json");
    let old = fs::read_to_string(&path).unwrap();
    let mut m: serde_json::Value = serde_json::from_str(&old).unwrap();
    let value = m["files"]["payload/entry.txt"].clone();
    m["files"]["payload/ENTRY.txt"] = value.clone();
    fs::write(&path, m.to_string()).unwrap();
    assert!(forma_ext::verify(&source).is_err());
    let duplicate = old.replace(
        &format!("{{\"payload/entry.txt\":{value}}}"),
        &format!("{{\"payload/entry.txt\":{value},\"payload/entry.txt\":{value}}}"),
    );
    assert_ne!(duplicate, old);
    fs::write(&path, duplicate).unwrap();
    assert!(forma_ext::verify(&source).is_err());
}

#[cfg(unix)]
#[test]
fn symlink_payload_never_escapes_selected_package() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("source");
    make_package(&source);
    let file = source.join("payload/entry.txt");
    let outside = root.join("outside.txt");
    fs::rename(&file, &outside).unwrap();
    // The target bytes have the original hash; the link, not the checksum,
    // makes the package unacceptable.
    symlink(&outside, &file).unwrap();
    assert!(forma_ext::verify(source).is_err());
    assert_eq!(fs::read(outside).unwrap(), b"fixture intentionally inert");
}

#[test]
fn catalog_distinguishes_staged_manifest_from_incomplete_and_invalid_slots() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let source = root.join("source");
    let registry = root.join("registry");
    fs::create_dir(&registry).unwrap();
    make_package(&source);
    let id = forma_ext::stage(&source, &registry).unwrap().id;
    let group = registry.join(id);
    fs::create_dir(group.join("2.0.0")).unwrap();
    fs::create_dir(group.join("3.0.0")).unwrap();
    fs::write(group.join("3.0.0/forma-extension.json"), b"truncated").unwrap();
    let catalog = forma_ext::catalog(&registry).unwrap();
    use forma_ext::CatalogState::*;
    assert_eq!(
        catalog
            .into_iter()
            .map(|item| item.state)
            .collect::<Vec<_>>(),
        [StagedManifestOnly, Incomplete, Invalid]
    );
}
