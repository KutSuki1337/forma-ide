//! DAP framing checks and opt-in acceptance against a real, separately
//! installed debugpy. The fixture is synthetic; no production trace logging.
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use forma_tools::dap::{FrameDecoder, FramedReader, FramedWriter, PythonLaunch, PythonSession};
use serde_json::json;
use tempfile::tempdir;

struct OneByte(Cursor<Vec<u8>>);

impl Read for OneByte {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.0.read(&mut buf[..1])
    }
}

#[test]
fn utf8_content_length_and_fragmented_or_coalesced_reads() {
    let a = json!({"seq":1,"type":"event","event":"test","body":"Привет 🇺🇸 中文"});
    let b =
        json!({"seq":2,"type":"response","request_seq":1,"success":true,"command":"initialize"});
    let mut writer = FramedWriter::new(Vec::new());
    writer.write_frame(&a).unwrap();
    writer.write_frame(&b).unwrap();
    let bytes = writer.into_inner();
    let mut slow = FramedReader::new(OneByte(Cursor::new(bytes.clone())));
    assert_eq!(slow.read_frame().unwrap(), Some(a.clone()));
    assert_eq!(slow.read_frame().unwrap(), Some(b.clone()));
    assert_eq!(slow.read_frame().unwrap(), None);

    let mut fast = FrameDecoder::new();
    fast.push(&bytes).unwrap();
    assert_eq!(fast.next_frame().unwrap(), Some(a));
    assert_eq!(fast.next_frame().unwrap(), Some(b));
    assert_eq!(fast.next_frame().unwrap(), None);
}

#[test]
fn rejects_duplicate_invalid_missing_and_out_of_bound_headers() {
    for bad in [
        &b"Content-Length: 2\r\ncontent-length: 2\r\n\r\n{}"[..],
        b"X-Note: yes\r\n\r\n{}",
        b"Content-Length: 0\r\n\r\n",
        b"Content-Length: +2\r\n\r\n{}",
        b"Content-Length: 1048577\r\n\r\n",
        b"Content-Length: 9999999999999999999999999\r\n\r\n",
        b"Content-Length: 2\nOther: no\r\n\r\n{}",
        b"Content-Length: 4\r\n\r\nnull",
        b"Content-Length: 2\r\n\r\n\xff\xfe",
    ] {
        let err = FramedReader::new(bad).read_frame().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{bad:?}");
    }
    let too_large = vec![b'x'; 2000];
    assert_eq!(
        FramedReader::new(too_large.as_slice())
            .read_frame()
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn distinguishes_eof_from_an_incomplete_frame() {
    let mut truncated = FramedReader::new(&b"Content-Length: 6\r\n\r\n{"[..]);
    assert_eq!(
        truncated.read_frame().unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

fn adapter() -> (PathBuf, PathBuf) {
    // Opt-in with absolute paths provisioned by the caller. Missing tools must
    // not silently mark the native acceptance test as passing.
    let python = PathBuf::from(
        std::env::var_os("FORMA_DAP_TEST_PYTHON")
            .expect("set FORMA_DAP_TEST_PYTHON to the trusted Python executable"),
    );
    let home = PathBuf::from(
        std::env::var_os("FORMA_DAP_TEST_HOME")
            .expect("set FORMA_DAP_TEST_HOME to the trusted debugpy package parent"),
    );
    assert!(python.is_absolute() && home.is_absolute());
    (python, home)
}

fn actual_spec(dir: &std::path::Path, line: u32) -> PythonLaunch {
    let (python, home) = adapter();
    let script = dir.join("discount fixture.py");
    std::fs::write(&script, include_str!("fixtures/discount.py")).unwrap();
    let mut spec = PythonLaunch::new(python, home, script);
    spec.breakpoints.push(line);
    spec
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_hits_verified_breakpoint_inspects_and_continues() {
    let dir = tempdir().unwrap();
    let spec = actual_spec(dir.path(), 7);
    let mut session = PythonSession::launch(&spec).unwrap();
    assert!(session.breakpoints()[0].verified);
    assert_eq!(session.breakpoints()[0].line, Some(7));
    assert_eq!(
        session.stack_trace(1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let stop = session.wait_for_stop().unwrap();
    assert_eq!(stop.reason, "breakpoint");
    assert!(!dir.path().join("debuggee-finished").exists());

    let frames = session.stack_trace(stop.thread_id).unwrap();
    assert_eq!(frames[0].name, "net");
    assert_eq!(frames[0].line, 7);
    let source = frames[0].source.as_ref().unwrap().path.as_deref().unwrap();
    assert!(source.ends_with("discount fixture.py"));
    let locals = session
        .scopes(frames[0].id)
        .unwrap()
        .into_iter()
        .find(|scope| scope.name == "Locals")
        .unwrap();
    let vars = session.variables(locals.variables_reference).unwrap();
    assert!(vars
        .iter()
        .any(|v| v.name == "subtotal" && v.value == "120"));
    assert!(vars.iter().any(|v| v.name == "discount" && v.value == "20"));
    session.continue_execution(stop.thread_id).unwrap();
    assert_eq!(session.wait_for_exit().unwrap(), Some(0));
    let (out, dropped) = session.take_output();
    assert_eq!(dropped, 0);
    assert!(out.iter().any(|o| o.text.contains("calculated 100")));
    assert!(out
        .iter()
        .any(|o| o.text.contains("fixture marker in env: False")));
    assert_eq!(
        std::fs::read(dir.path().join("debuggee-finished")).unwrap(),
        b"100"
    );
    session.disconnect().unwrap();
    assert!(!dir.path().join("__pycache__").exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_terminate_and_drop_prevent_paused_script_from_continuing() {
    let dir = tempdir().unwrap();
    let mut session = PythonSession::launch(&actual_spec(dir.path(), 7)).unwrap();
    assert_eq!(session.wait_for_stop().unwrap().reason, "breakpoint");
    session.terminate().unwrap();
    assert!(!dir.path().join("debuggee-finished").exists());

    let mut second = PythonSession::launch(&actual_spec(dir.path(), 7)).unwrap();
    assert_eq!(second.wait_for_stop().unwrap().reason, "breakpoint");
    drop(second);
    assert!(!dir.path().join("debuggee-finished").exists());
}

#[test]
#[ignore = "requires the real native Python runtime chosen for DAP acceptance"]
fn silent_adapter_times_out_and_never_runs_script() {
    // Deliberately non-DAP local peer to exercise I/O timeout and cleanup,
    // never acceptable evidence of debug functionality.
    let dir = tempdir().unwrap();
    let (python, _) = adapter();
    let peer = dir.path().join("debugpy/adapter");
    std::fs::create_dir_all(&peer).unwrap();
    let metadata = dir.path().join("debugpy-1.8.16.dist-info");
    std::fs::create_dir_all(&metadata).unwrap();
    std::fs::write(
        metadata.join("METADATA"),
        "Name: debugpy\nVersion: 1.8.16\n\n",
    )
    .unwrap();

    std::fs::write(peer.join("__main__.py"), "import time\ntime.sleep(10)\n").unwrap();
    let script = dir.path().join("must-not-run.py");
    std::fs::write(&script, "from pathlib import Path\nPath('ran').touch()\n").unwrap();
    let mut spec = PythonLaunch::new(python, dir.path(), &script);
    spec.breakpoints.push(1);
    spec.timeout = Duration::from_millis(170);
    let now = Instant::now();
    match PythonSession::launch(&spec) {
        Ok(_) => panic!("a silent peer must not launch the script"),
        Err(e) => assert_eq!(e.kind(), io::ErrorKind::TimedOut),
    }
    assert!(now.elapsed() < Duration::from_secs(3));
    assert!(!dir.path().join("ran").exists());
}

#[test]
fn rejects_unpinned_adapter_before_running_interpreter() {
    let dir = tempdir().unwrap();
    let script = dir.path().join("test script.py");
    std::fs::write(&script, "pass\n").unwrap();
    let fake_interpreter = dir
        .path()
        .join(format!("unrunnable{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&fake_interpreter, b"not an executable").unwrap();
    let home = dir.path().join("debugpy/adapter");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("__main__.py"),
        "raise RuntimeError('must not launch')\n",
    )
    .unwrap();
    let marker = dir.path().join("debugpy-1.8.16.dist-info");
    std::fs::create_dir_all(&marker).unwrap();
    std::fs::write(marker.join("METADATA"), "Name: debugpy\nVersion: 999\n\n").unwrap();
    let mut launch = PythonLaunch::new(fake_interpreter, dir.path(), script);
    launch.breakpoints.push(1);
    let error = match PythonSession::launch(&launch) {
        Ok(_) => panic!("unpinned adapter must not start"),
        Err(e) => e,
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

fn threads_spec(dir: &std::path::Path, workers: usize, two_stops: bool) -> PythonLaunch {
    let (python, home) = adapter();
    let script = dir.join("paused threads synthetic.py");
    let text = include_str!("fixtures/paused_threads.py")
        .replace("FORMA_WORKER_COUNT", &workers.to_string());
    let marker = |needle: &str| {
        text.lines()
            .position(|line| line.ends_with(needle))
            .unwrap() as u32
            + 1
    };
    std::fs::write(&script, &text).unwrap();
    let mut launch = PythonLaunch::new(python, home, script);
    launch.breakpoints.push(marker("# FORMA_FIRST_PAUSE"));
    if two_stops {
        launch.breakpoints.push(marker("# FORMA_SECOND_PAUSE"));
    }
    launch
}

fn fixture_pid(dir: &std::path::Path) -> u32 {
    let pid: u32 = std::fs::read_to_string(dir.join("paused-fixture-pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(pid > 1);
    #[cfg(target_os = "linux")]
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
    pid
}

fn assert_fixture_closed(dir: &std::path::Path, _pid: u32) {
    assert!(!dir.join("after-thread-stops").exists());
    #[cfg(target_os = "linux")]
    {
        let address = format!("/proc/{_pid}");
        let deadline = Instant::now() + Duration::from_secs(3);
        while std::path::Path::new(&address).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !std::path::Path::new(&address).exists(),
            "owned fixture process must be reaped"
        );
    }
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_paused_threads_tracks_two_verified_stops_without_names() {
    let dir = tempdir().unwrap();
    let spec = threads_spec(dir.path(), 1, true);
    let mut session = PythonSession::launch(&spec).unwrap();
    assert!(session.breakpoints().iter().all(|bp| bp.verified));
    assert_eq!(
        session.paused_threads().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let stop = session.wait_for_stop().unwrap();
    let pid = fixture_pid(dir.path());
    assert_eq!(stop.reason, "breakpoint");
    let first = session.paused_threads().unwrap();
    assert_eq!(first.stopped_thread_id, stop.thread_id);
    assert_eq!(first.all_threads_stopped, Some(true));
    assert!(first.thread_ids.len() >= 2);
    assert!(first.thread_ids.contains(&stop.thread_id));
    assert!(!format!("{first:?}").contains("THREAD_PRIVATE"));
    assert!(!dir.path().join("between-thread-stops").exists());
    assert_eq!(session.paused_threads().unwrap(), first);
    session.continue_execution(stop.thread_id).unwrap();
    assert_eq!(
        session.paused_threads().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    let second_stop = session.wait_for_stop().unwrap();
    let second = session.paused_threads().unwrap();
    assert!(second.generation > first.generation);
    assert_eq!(second.stopped_thread_id, second_stop.thread_id);
    assert_eq!(second.thread_ids, first.thread_ids);
    assert!(dir.path().join("between-thread-stops").is_file());
    session.terminate().unwrap();
    assert_fixture_closed(dir.path(), pid);
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_over_limit_threads_abort_and_reap_the_paused_debuggee() {
    let dir = tempdir().unwrap();
    let mut session = PythonSession::launch(&threads_spec(dir.path(), 64, false)).unwrap();
    assert_eq!(session.wait_for_stop().unwrap().reason, "breakpoint");
    let pid = fixture_pid(dir.path());
    let error = session.paused_threads().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains("1 to 64 rows"));
    assert!(!error.to_string().contains("THREAD_PRIVATE"));
    assert_eq!(
        session.paused_threads().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!dir.path().join("between-thread-stops").exists());
    assert_fixture_closed(dir.path(), pid);
}

#[test]
#[ignore = "requires explicitly supplied local CPython; synthetic protocol failure fixture only"]
fn thread_errors_and_stale_responses_discard_the_session_and_reap_its_owned_child() {
    let (python, _) = adapter();
    for scenario in [
        "duplicate",
        "continued",
        "newer_stop",
        "exited",
        "terminated",
        "timeout",
    ] {
        let dir = tempdir().unwrap();
        let peer = dir.path().join("debugpy/adapter");
        let metadata = dir.path().join("debugpy-1.8.16.dist-info");
        std::fs::create_dir_all(&peer).unwrap();
        std::fs::create_dir_all(&metadata).unwrap();
        std::fs::write(
            metadata.join("METADATA"),
            "Name: debugpy\nVersion: 1.8.16\n\n",
        )
        .unwrap();
        std::fs::write(
            peer.join("__main__.py"),
            include_str!("fixtures/dap_threads_peer.py"),
        )
        .unwrap();
        std::fs::write(dir.path().join("peer-scenario"), scenario).unwrap();
        let child = dir.path().join("owned-child.py");
        std::fs::write(&child, "import os, time\nfrom pathlib import Path\nPath('pending-fixture-pid').write_text(str(os.getpid()))\nPath('pending-fixture-pid').replace('paused-fixture-pid')\ntime.sleep(50)\nPath('after-thread-stops').touch()\n").unwrap();
        let mut spec = PythonLaunch::new(&python, dir.path(), child);
        spec.breakpoints.push(1);
        spec.timeout = Duration::from_secs(2);
        let mut session = PythonSession::launch(&spec).unwrap();
        assert_eq!(session.wait_for_stop().unwrap().thread_id, 11);
        let pid = fixture_pid(dir.path());
        let started = Instant::now();
        let error = session.paused_threads().unwrap_err();
        if scenario == "timeout" {
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(5));
        } else if scenario == "duplicate" {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(error.to_string().contains("duplicate debug thread ID"));
        } else {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(
                error.to_string().contains("changed state"),
                "{scenario}: {error}"
            );
        }
        assert!(!error.to_string().contains("PEER_UNSHARED"));
        assert_eq!(
            session.paused_threads().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_fixture_closed(dir.path(), pid);
    }
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_steps_over_one_call_and_terminates_at_the_following_line() {
    let dir = tempdir().unwrap();
    let (python, home) = adapter();
    let script = dir.path().join("step fixture λ.py");
    let source = include_str!("fixtures/step_over.py");
    let line = |marker: &str| {
        source
            .lines()
            .position(|line| line.ends_with(marker))
            .unwrap() as u32
            + 1
    };
    let from = line("# FORMA_STEP_OVER_FROM");
    let to = line("# FORMA_STEP_OVER_TO");
    std::fs::write(&script, source).unwrap();
    let mut launch = PythonLaunch::new(python, home, script.clone());
    launch.breakpoints.push(from);
    let step = forma_tools::dap::step_over_once(&launch).unwrap();
    assert_eq!((step.from_line, step.to_line), (from, to));
    assert!(step.thread_id > 0);
    assert_eq!(
        std::fs::read(dir.path().join("step-over-call-ran")).unwrap(),
        b"synthetic call completed"
    );
    assert!(!dir.path().join("step-over-following-line-ran").exists());
    assert_eq!(std::fs::read_to_string(script).unwrap(), source);
    assert!(!dir.path().join("__pycache__").exists());

    // Verify only the known PID emitted by this owned synthetic child.
    #[cfg(target_os = "linux")]
    {
        let pid: u32 = std::fs::read_to_string(dir.path().join("step-over-owned-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 1);
        assert_fixture_closed(dir.path(), pid);
    }
}

#[test]
#[ignore = "requires separately provisioned local debugpy 1.8.16 and CPython"]
fn actual_debugpy_refuses_step_over_with_more_than_one_reported_thread() {
    let dir = tempdir().unwrap();
    let error = forma_tools::dap::step_over_once(&threads_spec(dir.path(), 1, false)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "step-over requires one verified paused thread"
    );
    assert!(!dir.path().join("between-thread-stops").exists());
    #[cfg(target_os = "linux")]
    {
        let pid: u32 = std::fs::read_to_string(dir.path().join("paused-fixture-pid"))
            .unwrap()
            .parse()
            .unwrap();
        assert!(pid > 1);
        assert_fixture_closed(dir.path(), pid);
    }
}
