//! Real subprocess integration tests; no shell, mock process, or OS-specific
//! echo/sleep utilities. The helper is an ordinary Rust executable compiled
//! once while concurrent tests hold it; its temporary directory is RAII-owned.
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use forma_tools::{run, CommandSpec, Stream, TaskHandle, TaskRunner};
use tempfile::{tempdir, TempDir};

struct Fixture {
    exe: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn spec(&self, action: &str) -> CommandSpec {
        CommandSpec::new(&self.exe)
            .arg(action)
            .timeout(Duration::from_secs(6))
    }
}

fn rustc() -> OsString {
    std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"))
}

fn fixture() -> Arc<Fixture> {
    static SHARED: Mutex<Weak<Fixture>> = Mutex::new(Weak::new());
    let mut shared = SHARED.lock().unwrap();
    if let Some(alive) = shared.upgrade() {
        return alive;
    }
    let dir = tempdir().unwrap();
    let exe = dir
        .path()
        .join(format!("worker{}", std::env::consts::EXE_SUFFIX));
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/worker.rs");
    let output = Command::new(rustc())
        .arg("--edition=2021")
        .arg(source)
        .arg("-o")
        .arg(&exe)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "rustc: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fixture = Arc::new(Fixture { exe, _dir: dir });
    *shared = Arc::downgrade(&fixture);
    fixture
}

fn wait_for_event(task: &TaskHandle, bytes: &[u8]) {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        while let Some(event) = task.try_event() {
            if event.stream == Stream::Stdout {
                seen.extend_from_slice(&event.bytes);
            }
        }
        if seen.windows(bytes.len()).any(|s| s == bytes) {
            return;
        }
        assert!(
            task.try_result().unwrap().is_none(),
            "child exited before emitting expected output"
        );
        thread::sleep(Duration::from_millis(5));
    }
    panic!("no live output: {}", String::from_utf8_lossy(&seen));
}

#[test]
fn nonzero_exit_and_independent_binary_streams() {
    let child = fixture();
    let r = run(&child.spec("emit")).unwrap();
    assert_eq!(r.stdout, b"\x00\xFF\r\nstdout\n");
    assert_eq!(r.stderr, b"\xEF\xBB\xBFstderr!");
    assert_eq!(r.exit_code, Some(17));
    assert_eq!(r.signal, None);
    assert!(!r.stdout_truncated && !r.stderr_truncated);
    assert!(!r.success() && !r.cancelled && !r.timed_out);
}

#[test]
fn spaces_quotes_metacharacters_and_empty_arguments_are_literal() {
    let child = fixture();
    let mut args: Vec<OsString> = ["two words", "", "a\"b\\", "$HOME; & | (x) > y", "λ Ж 中文"]
        .iter()
        .map(OsString::from)
        .collect();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        args.push(OsString::from_vec(vec![0xf0, 0x80]));
    }
    #[cfg(windows)]
    args.push(OsString::from("%PATH%^!"));
    let r = run(&child.spec("args").args(&args)).unwrap();
    let mut expected = Vec::new();
    for arg in args {
        let bytes = OsStr::new(&arg).as_encoded_bytes();
        expected.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        expected.extend_from_slice(bytes);
    }
    assert!(r.success());
    assert_eq!(r.stdout, expected);
}

#[test]
fn cwd_is_used_and_stdin_is_closed() {
    let child = fixture();
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("build-input.txt"), b"workspace bytes").unwrap();
    assert_eq!(
        run(&child.spec("cwd").cwd(dir.path())).unwrap().stdout,
        b"workspace bytes"
    );
    assert_eq!(run(&child.spec("stdin")).unwrap().stdout, b"0");
}

#[test]
fn output_overflow_drains_both_streams_even_without_a_live_consumer() {
    let child = fixture();
    let runner = TaskRunner::new(1);
    let task = runner
        .start(child.spec("flood").capture_limit(257))
        .unwrap();
    let r = task.wait().unwrap();
    assert!(r.success(), "{r:?}");
    assert_eq!(r.stdout, vec![b'o'; 257]);
    assert_eq!(r.stderr, vec![b'e'; 257]);
    assert_eq!((r.stdout_bytes, r.stderr_bytes), (2_097_152, 2_097_152));
    assert!(r.stdout_truncated && r.stderr_truncated);
    assert!(r.dropped_live_chunks > 0);
    assert_eq!(runner.active(), 0);
}

#[test]
fn no_queue_cancel_with_live_output_and_immediate_reuse() {
    let child = fixture();
    let runner = TaskRunner::new(1);
    let task = runner.start(child.spec("hold")).unwrap();
    assert_eq!(
        runner
            .clone()
            .start(child.spec("stdin"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    wait_for_event(&task, b"ready");
    task.cancel();
    let r = task.wait().unwrap();
    assert!(r.cancelled && !r.timed_out && !r.success());
    assert_eq!(r.stdout, b"ready\n");
    assert_eq!(runner.active(), 0);
    assert!(runner
        .start(child.spec("stdin"))
        .unwrap()
        .wait()
        .unwrap()
        .success());
}

#[test]
fn deadline_reaps_tool_and_drop_does_not_strand_a_slot() {
    let child = fixture();
    let r = run(&child.spec("hold").timeout(Duration::from_millis(120))).unwrap();
    assert!(r.timed_out && !r.cancelled && !r.success());
    #[cfg(unix)]
    assert_eq!(r.signal, Some(libc::SIGKILL));
    let runner = TaskRunner::new(1);
    let task = runner.start(child.spec("hold")).unwrap();
    wait_for_event(&task, b"ready");
    drop(task);
    let deadline = Instant::now() + Duration::from_secs(4);
    while runner.active() != 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runner.active(), 0);
}

#[test]
fn cancellation_and_normal_exit_both_close_descendant_writers() {
    let child = fixture();
    let dir = tempdir().unwrap();
    let runner = TaskRunner::new(1);
    let task = runner
        .start(child.spec("tree").arg(dir.path().join("leaf-1")))
        .unwrap();
    wait_for_event(&task, b"leaf-ready");
    task.cancel();
    let r = task.wait().unwrap();
    // The leaf sleeps for 8s with both writers open. Seeing EOF (instead of
    // "truncated" after the 200ms drain grace) proves its writers closed.
    assert!(
        r.cancelled && !r.stdout_truncated && !r.stderr_truncated,
        "{r:?}"
    );
    let marker = dir.path().join("leaf-2");
    let orphan = run(&child.spec("orphan").arg(&marker)).unwrap();
    assert!(marker.exists());
    assert!(
        orphan.success() && !orphan.stdout_truncated && !orphan.stderr_truncated,
        "{orphan:?}"
    );
}

#[test]
fn failed_worker_cannot_modify_unrelated_buffer_and_runner_is_reusable() {
    let child = fixture();
    let mut unsaved = String::from("fn draft() {");
    let runner = TaskRunner::new(1);
    let task = runner.start(child.spec("panic")).unwrap();
    unsaved.push('}');
    let r = task.wait().unwrap();
    assert!(!r.success());
    assert!(String::from_utf8_lossy(&r.stderr).contains("controlled fixture failure"));
    assert_eq!(unsaved, "fn draft() {}");
    assert!(runner
        .start(child.spec("stdin"))
        .unwrap()
        .wait()
        .unwrap()
        .success());
}

#[test]
fn lookup_failure_is_not_an_exit_code_and_zero_capacity_never_spawns() {
    let dir = tempdir().unwrap();
    let spec = CommandSpec::new(dir.path().join("no-such-tool"));
    assert_eq!(run(&spec).unwrap_err().kind(), io::ErrorKind::NotFound);
    let runner = TaskRunner::new(1);
    assert_eq!(
        runner
            .start(spec.clone())
            .unwrap()
            .wait()
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(runner.active(), 0);
    assert_eq!(
        TaskRunner::new(0).start(spec).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(
        run(&CommandSpec::new("")).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn real_rust_test_binary_is_built_and_executed_by_supervisor() {
    let dir = tempdir().unwrap();
    let exe = dir
        .path()
        .join(format!("fixture tests{}", std::env::consts::EXE_SUFFIX));
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cost.rs");
    let compile = CommandSpec::new(rustc())
        .args(["--edition=2021", "--test"])
        .arg(source)
        .arg("-o")
        .arg(&exe);
    let built = run(&compile).unwrap();
    assert!(
        built.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let tested = run(&CommandSpec::new(exe).arg("--nocapture")).unwrap();
    assert!(tested.success());
    assert!(String::from_utf8_lossy(&tested.stdout).contains("2 passed; 0 failed"));
}

#[cfg(windows)]
#[test]
fn windows_batch_launches_are_rejected_before_spawn() {
    for name in ["script.cmd", "script.bat", "SCRIPT.BAT", "script.cmd."] {
        let err = run(&CommandSpec::new(name).arg("%PATH%")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn child_environment_is_allowlisted() {
    // Use a separate libtest process, so the main parallel test process never
    // mutates shared environment state. This is a local made-up marker only.
    const SENTINEL: &str = "FORMA_FIXTURE_API_KEY";
    let name = "child_environment_is_allowlisted";
    if std::env::var_os(SENTINEL).is_none() {
        let own = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(SENTINEL, "synthetic-fixture-not-a-credential")
            .output()
            .unwrap();
        assert!(
            own.status.success(),
            "{}",
            String::from_utf8_lossy(&own.stderr)
        );
        return;
    }
    let child = fixture();
    let result = run(&child.spec("envcheck")).unwrap();
    assert!(result.success());
    assert_eq!(result.stdout, b"sentinel-present:false;path-present:true");
}

#[test]
fn explicit_binary_stdin_drains_both_outputs_and_closes_at_end() {
    use forma_tools::MAX_STDIN_BYTES;
    let child = fixture();
    let mut payload = vec![0u8; MAX_STDIN_BYTES];
    for (i, byte) in payload.iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    let spec = child
        .spec("feed")
        .capture_limit(MAX_STDIN_BYTES + 128 * 1024)
        .stdin_bytes(&payload)
        .unwrap();
    let result = TaskRunner::new(1).start(spec).unwrap().wait().unwrap();
    assert!(result.success(), "{result:?}");
    assert!(!result.stdin_closed_early && !result.stdout_truncated && !result.stderr_truncated);
    assert_eq!(result.stdin_written, payload.len());
    assert_eq!(&result.stdout[..128 * 1024], vec![b'o'; 128 * 1024]);
    assert_eq!(&result.stdout[128 * 1024..], payload);
    assert_eq!(result.stderr, vec![b'e'; 128 * 1024]);
}

#[test]
fn early_stdin_closure_is_not_silently_reported_as_success() {
    let child = fixture();
    let payload = vec![0xA7u8; forma_tools::MAX_STDIN_BYTES];
    let actual = run(&child.spec("reject-input").stdin_bytes(&payload).unwrap()).unwrap();
    assert_eq!(actual.exit_code, Some(0));
    assert_eq!(actual.stdout, b"input ignored\n");
    assert!(actual.stdin_closed_early && actual.stdin_written < payload.len());
    assert!(!actual.success() && !actual.timed_out && !actual.cancelled);
}

#[test]
fn bounded_stdin_does_not_prevent_timeout_or_background_cancellation() {
    use forma_tools::MAX_STDIN_BYTES;
    let child = fixture();
    let payload = vec![0x7Fu8; MAX_STDIN_BYTES];
    let timed = run(&child
        .spec("hold")
        .stdin_bytes(&payload)
        .unwrap()
        .timeout(Duration::from_millis(180)))
    .unwrap();
    assert!(timed.timed_out && timed.stdin_written < MAX_STDIN_BYTES && !timed.stdin_closed_early);
    let runner = TaskRunner::new(1);
    let task = runner
        .start(child.spec("hold").stdin_bytes(payload).unwrap())
        .unwrap();
    wait_for_event(&task, b"ready");
    task.cancel();
    let cancelled = task.wait().unwrap();
    assert!(
        cancelled.cancelled
            && cancelled.stdin_written < MAX_STDIN_BYTES
            && !cancelled.stdin_closed_early
    );
    assert!(runner
        .start(child.spec("stdin"))
        .unwrap()
        .wait()
        .unwrap()
        .success());
    assert_eq!(runner.active(), 0);
}

#[test]
fn oversized_stdin_is_rejected_before_start_and_default_is_still_empty() {
    let child = fixture();
    let too_large = vec![0; forma_tools::MAX_STDIN_BYTES + 1];
    let err = match child.spec("stdin").stdin_bytes(too_large) {
        Ok(_) => panic!("oversized stdin accepted"),
        Err(e) => e,
    };
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    let actual = run(&child.spec("stdin")).unwrap();
    assert_eq!(actual.stdout, b"0");
    assert_eq!(actual.stdin_written, 0);
    assert!(!actual.stdin_closed_early);
}
