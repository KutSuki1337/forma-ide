use std::io::Write;
use std::process::Command;

use super::*;

const MODE: &str = "FORMA_TOOL_VERSION_SYNTHETIC_MODE";
const PARENT: &str = "FORMA_TOOL_VERSION_SYNTHETIC_PARENT";
const SECRET_NAME: &str = "FORMA_TEST_UNRELATED_CREDENTIAL";

#[test]
fn inventory_is_metadata_only_and_rejects_relative_paths_and_shell_launchers() {
    let private = tempfile::tempdir().unwrap();
    let marker = private.path().join("executed");
    let node = private.path().join(native_name("node"));
    // Deliberately inert fixture: a matching PATH name is not an executable
    // identity. Never call this file from the test, aside from the rejected
    // explicit probe which first requires a native header.
    fs::write(&node, b"#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            &node,
            format!("#!/bin/sh\nprintf unexpected > '{}'\n", marker.display()),
        )
        .unwrap();
    }
    let path =
        std::env::join_paths([Path::new("."), Path::new("relative"), private.path()]).unwrap();
    let inventory = discover_in(&path, None).unwrap();
    assert_eq!(inventory.candidates.len(), 1);
    assert_eq!(inventory.candidates[0].tool, Tool::Node);
    assert!(!marker.exists());
    assert!(probe(Selection::Executable {
        tool: Tool::Node,
        path: &node
    })
    .unwrap_err()
    .to_string()
    .contains("native executable"));
    assert!(probe(Selection::Executable {
        tool: Tool::Node,
        path: Path::new("relative-node")
    })
    .is_err());
    assert!(!marker.exists());
}

#[test]
fn distinguishes_managed_rustup_and_real_installed_paths_without_running_either() {
    let dir = tempfile::tempdir().unwrap();
    let path_bin = dir.path().join("path-bin");
    let rustup = dir.path().join("rustup-home");
    let rust_bin = rustup.join("toolchains/fixture-installed/bin");
    fs::create_dir_all(&path_bin).unwrap();
    fs::create_dir_all(&rust_bin).unwrap();
    let shim = path_bin.join(native_name("cargo"));
    fs::write(&shim, b"synthetic metadata only").unwrap();
    fs::write(path_bin.join(native_name("rustup")), []).unwrap();
    fs::write(rust_bin.join(native_name("cargo")), []).unwrap();
    let path = std::env::join_paths([path_bin]).unwrap();
    let yes = discover_in(&path, Some(&rustup)).unwrap();
    assert!(yes
        .candidates
        .iter()
        .any(|candidate| candidate.tool == Tool::Cargo
            && candidate.origin == CandidateOrigin::InstalledRustToolchain
            && candidate.kind == CandidateKind::ExecutableCandidate));
    assert!(yes
        .candidates
        .iter()
        .any(|candidate| candidate.tool == Tool::Cargo
            && candidate.origin == CandidateOrigin::Path
            && candidate.kind == CandidateKind::ManagedLauncher));
    assert!(probe(Selection::Executable {
        tool: Tool::Cargo,
        path: &shim
    })
    .unwrap_err()
    .to_string()
    .contains("launcher"));
}

#[test]
fn discovery_and_version_output_are_bounded_and_do_not_echo_arbitrary_text() {
    let dir = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for i in 0..=MAX_DIRECTORIES {
        paths.push(dir.path().join(format!("path-{i}")));
    }
    let search = std::env::join_paths(paths).unwrap();
    assert!(discover_in(&search, None).unwrap().capped);
    let result = RunResult {
        exit_code: Some(0),
        stdout: b"v1.2.3\nnot a version field\n".to_vec(),
        ..Default::default()
    };
    assert_eq!(read_outcome(Tool::Node, result).unwrap().number, "1.2.3");
    let synthetic = "simulated-diagnostic-not-to-return";
    let result = RunResult {
        exit_code: Some(6),
        stderr: synthetic.as_bytes().to_vec(),
        ..Default::default()
    };
    let error = read_outcome(Tool::Node, result).unwrap_err();
    assert!(!error.to_string().contains(synthetic));
}

#[test]
fn version_fixture_child() {
    match std::env::var(MODE).ok().as_deref() {
        Some("isolated") => {
            assert!(std::env::var_os(SECRET_NAME).is_none());
            assert!(std::env::var_os(PARENT).is_none());
            let home = PathBuf::from(std::env::var_os("HOME").unwrap());
            let cwd = std::env::current_dir().unwrap();
            assert_eq!(home.canonicalize().unwrap(), cwd.canonicalize().unwrap());
            assert_eq!(
                PathBuf::from(std::env::var_os("PATH").unwrap())
                    .canonicalize()
                    .unwrap(),
                cwd.canonicalize().unwrap()
            );
            assert!(std::env::var_os("RUSTUP_TOOLCHAIN").is_none());
            let mut byte = [0];
            assert_eq!(std::io::Read::read(&mut io::stdin(), &mut byte).unwrap(), 0);
        }
        Some("overlong") => {
            io::stdout()
                .write_all(&vec![b'x'; OUTPUT_LIMIT + 500])
                .unwrap();
            io::stdout().flush().unwrap();
        }
        Some("wait") => std::thread::sleep(Duration::from_secs(8)),
        _ => {}
    }
}

fn fixture_command(private: &Path) -> CommandSpec {
    let local = paths::LocalPaths::new().unwrap();
    let exe = local.plain_file(&std::env::current_exe().unwrap()).unwrap();
    let temp = local
        .command_path(&local.canonical_local(private).unwrap())
        .unwrap();
    version_profile(&local, &exe, &temp).unwrap().args([
        "--exact",
        "toolchains::tests::version_fixture_child",
        "--nocapture",
    ])
}

#[test]
fn isolated_fixture_parent() {
    if std::env::var_os(PARENT).is_none() {
        return;
    }
    assert!(std::env::var_os(SECRET_NAME).is_some());
    let directory = tempfile::tempdir().unwrap();
    let original = fixture_command(directory.path()).env(MODE, "isolated");
    let child = run(&original).unwrap();
    assert!(
        child.success(),
        "isolated synthetic child exited unsuccessfully"
    );
}

#[test]
fn real_child_probe_has_empty_profile_closed_stdin_and_no_inherited_synthetic_secret() {
    let exe = std::env::current_exe().unwrap();
    let status = Command::new(exe)
        .args([
            "--exact",
            "toolchains::tests::isolated_fixture_parent",
            "--nocapture",
        ])
        .env(PARENT, "synthetic-parent")
        .env(SECRET_NAME, "synthetic-nothing-sensitive")
        .env("RUSTUP_TOOLCHAIN", "synthetic-toolchain-not-to-inherit")
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "synthetic probe profile fixture failed"
    );
}

#[test]
fn real_child_output_and_deadline_are_enforced() {
    let directory = tempfile::tempdir().unwrap();
    let base = fixture_command(directory.path());
    let too_much = run(&base.clone().env(MODE, "overlong")).unwrap();
    assert!(too_much.stdout_truncated);
    assert_eq!(too_much.stdout.len(), OUTPUT_LIMIT);
    assert!(read_outcome(Tool::Node, too_much)
        .unwrap_err()
        .to_string()
        .contains("capture limit"));
    let before = std::time::Instant::now();
    let stopped = run(&base.env(MODE, "wait").timeout(Duration::from_millis(100))).unwrap();
    assert_eq!(
        read_outcome(Tool::Node, stopped).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(before.elapsed() < Duration::from_secs(5));
}

#[cfg(target_os = "linux")]
#[test]
fn invalid_native_header_cannot_fall_back_to_a_shell() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("node");
    let marker = dir.path().join("shell-fallback");
    let quoted = marker.display().to_string().replace('\'', "'\\''");
    let mut exact = b"\x7fELF\n".to_vec();
    writeln!(exact, "printf fixture > '{quoted}'").unwrap();
    fs::write(&file, exact).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(probe(Selection::Executable {
        tool: Tool::Node,
        path: &file
    })
    .is_err());
    assert!(!marker.exists());
}

#[test]
fn npm_uses_distinct_empty_files_and_offline_settings() {
    let profile = tempfile::tempdir().unwrap();
    let spec = npm_profile(CommandSpec::new("unused-fixture"), profile.path()).unwrap();
    let env = |name| {
        spec.environment
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
            .unwrap()
    };
    let user = env("NPM_CONFIG_USERCONFIG");
    let global = env("NPM_CONFIG_GLOBALCONFIG");
    assert_ne!(user, global);
    assert!(Path::new(user).starts_with(profile.path()));
    assert!(Path::new(global).starts_with(profile.path()));
    assert_eq!(fs::read(user).unwrap(), b"");
    assert_eq!(fs::read(global).unwrap(), b"");
    assert_eq!(env("NPM_CONFIG_OFFLINE"), "true");
    assert_eq!(env("NPM_CONFIG_UPDATE_NOTIFIER"), "false");
}

#[cfg(windows)]
#[test]
fn windows_unc_device_and_stream_paths_fail_lexically() {
    for value in [
        r"\\example.invalid\share\node.exe",
        r"\\?\UNC\example.invalid\share\node.exe",
        r"\\.\C:\node.exe",
        r"C:\tools\node.exe:alternate",
        r"C:\tools\NUL.exe",
    ] {
        assert!(!paths::local_absolute(Path::new(value)));
    }
}
