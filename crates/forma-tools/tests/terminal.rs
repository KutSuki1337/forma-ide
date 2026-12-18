#![cfg(unix)]
//! Real Unix PTY acceptance. These exercise the native slave, not pipe mocks;
//! Windows ConPTY has a separate platform-runtime gate.

use std::io;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use forma_tools::terminal::{
    Key, TerminalExit, TerminalSession, TerminalSize, TerminalSpec, MAX_INPUT_BYTES, MAX_SESSIONS,
};

fn shell_script(script: &str) -> TerminalSpec {
    TerminalSpec::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .timeout(Duration::from_secs(8))
}

fn await_text(term: &TerminalSession, display: &mut String, marker: &str) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        while let Some(out) = term.try_output() {
            display.push_str(&out.text);
        }
        if display.contains(marker) {
            return;
        }
        assert!(term.try_exit().unwrap().is_none(), "{display:?}");
        thread::sleep(Duration::from_millis(5));
    }
    panic!("did not receive {marker:?}; output: {display:?}");
}

fn await_exit(term: &TerminalSession, display: &mut String) -> TerminalExit {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if let Some(exit) = term.try_exit().unwrap() {
            while let Some(out) = term.try_output() {
                display.push_str(&out.text);
            }
            return exit;
        }
        while let Some(out) = term.try_output() {
            display.push_str(&out.text);
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("terminal did not exit: {display:?}");
}

#[test]
fn real_tty_resize_unicode_enter_and_safe_output() {
    // All shell commands are fixture literals, not constructed from input.
    let spec = shell_script(
        r#"
        test -t 0 && test -t 1 && test -t 2 || exit 99
        printf 'TTY yes '; stty size
        IFS= read -r line || exit 98
        printf '\033[32mBUFFER[%s]\033[0m\n' "$line"
        printf '\033]52;c;STATE_CHANGE_DISALLOWED\007\033PqPAYLOAD\033\\done\n'
        printf 'NEW '; stty size
        exit 19
    "#,
    )
    .size(TerminalSize::new(23, 71).unwrap());
    let term = TerminalSession::launch(spec).unwrap();
    let mut display = String::new();
    await_text(&term, &mut display, "TTY yes 23 71");
    let new_size = TerminalSize::new(36, 101).unwrap();
    term.resize(new_size).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while term.actual_size() != Some(new_size) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(term.actual_size(), Some(new_size));
    term.type_text("中文 λ café ✅").unwrap();
    term.press(Key::Enter).unwrap();
    let exit = await_exit(&term, &mut display);
    assert_eq!(exit.exit_code, Some(19));
    assert!(!exit.incomplete_output, "{display:?}");
    assert!(display.contains("BUFFER[中文 λ café ✅]"));
    assert!(display.contains("NEW 36 101"));
    assert!(display.contains("done"));
    assert!(
        !display.contains("STATE_CHANGE_DISALLOWED")
            && !display.contains("PAYLOAD")
            && !display.contains('\x1b')
    );
}

#[test]
fn ctrl_and_navigation_bytes_go_to_the_real_slave() {
    let spec = shell_script(
        r#"
        stty -echo -icanon min 1 time 0 || exit 99
        printf 'ready\n'
        codes=$(od -An -tu1 -N 3) || exit 98
        printf 'CODES<%s>\n\n' "$codes"
    "#,
    );
    let term = TerminalSession::launch(spec).unwrap();
    let mut display = String::new();
    await_text(&term, &mut display, "ready");
    term.press(Key::Up).unwrap();
    let exit = await_exit(&term, &mut display);
    assert!(
        exit.success() && !exit.incomplete_output,
        "{exit:?}: {display:?}"
    );
    assert_eq!(exit.dropped_output, 0, "{display:?}");
    // Apple od -A n emits an extra blank line. The explicit frame isolates
    // the numbers and the fixture keeps a blank trailer on all hosts.
    let codes = display
        .split_once("CODES<")
        .and_then(|(_, frame)| frame.split_once('>'))
        .map(|(codes, _)| codes)
        .unwrap_or_else(|| panic!("missing byte frame: {display:?}"));
    let codes: Vec<u8> = codes
        .split_ascii_whitespace()
        .map(|value| value.parse().expect("od decoded a decimal byte"))
        .collect();
    assert_eq!(codes, [27, 91, 65], "{display:?}");
}

#[test]
fn ctrl_c_interrupts_native_foreground_process() {
    let term = TerminalSession::launch(shell_script(
        "trap 'printf interrupted; exit 29' INT; printf 'ready\n'; while :; do sleep 0.1; done",
    ))
    .unwrap();
    let mut display = String::new();
    await_text(&term, &mut display, "ready");
    term.press(Key::Ctrl('c')).unwrap();
    let exit = await_exit(&term, &mut display);
    assert_eq!(exit.exit_code, Some(29));
    assert!(!exit.stopped && display.contains("interrupted"));
}

#[test]
fn unread_output_and_input_stay_bounded() {
    let term = TerminalSession::launch(shell_script(
        "yes 'terminal synthetic text' | head -n 90000",
    ))
    .unwrap();
    let exit = term.wait().unwrap();
    assert!(exit.success());
    assert!(exit.dropped_output > 8192);
    let term = TerminalSession::launch(shell_script("printf 'ready\n'; sleep 5")).unwrap();
    let mut display = String::new();
    await_text(&term, &mut display, "ready");
    assert_eq!(
        term.send_input(&vec![0; MAX_INPUT_BYTES + 1])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let block = [b'x'; MAX_INPUT_BYTES];
    let mut overloaded = false;
    for _ in 0..MAX_INPUT_BYTES {
        if let Err(e) = term.send_input(&block) {
            assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
            overloaded = true;
            break;
        }
    }
    assert!(overloaded);
    term.stop();
    assert!(term.wait().unwrap().stopped);
}

#[test]
fn stop_and_timeout_reap_leader_and_same_group_child() {
    let dir = tempfile::tempdir().unwrap();
    let pid_path = dir.path().join("child-pid");
    let spec = shell_script(
        r#"
        (trap '' HUP; sleep 6; printf late > late.txt) &
        printf '%s' "$!" > child-pid
        printf 'running\n'
        wait
    "#,
    )
    .cwd(dir.path());
    let terminal = TerminalSession::launch(spec).unwrap();
    let mut display = String::new();
    await_text(&terminal, &mut display, "running");
    let pid: libc::pid_t = std::fs::read_to_string(pid_path).unwrap().parse().unwrap();
    terminal.stop();
    let stopped = terminal.wait().unwrap();
    assert!(stopped.stopped && !stopped.timed_out);
    #[cfg(target_os = "linux")]
    {
        let until = Instant::now() + Duration::from_secs(1);
        while let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if stat
                .rsplit_once(')')
                .and_then(|(_, right)| right.split_whitespace().next())
                == Some("Z")
            {
                break;
            }
            assert!(Instant::now() < until, "child still running");
            thread::sleep(Duration::from_millis(5));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
    assert!(!dir.path().join("late.txt").exists());
    let timed = TerminalSession::launch(shell_script("sleep 6").timeout(Duration::from_millis(90)))
        .unwrap()
        .wait()
        .unwrap();
    assert!(timed.timed_out && !timed.stopped);
    assert_eq!(
        timed.signal,
        Some(libc::SIGKILL),
        "PTY hangup must not win shutdown"
    );
}

#[test]
fn environment_only_forwards_allowlisted_names() {
    const SENTINEL: &str = "FORMA_FIXTURE_TERMINAL_API_KEY";
    if std::env::var_os(SENTINEL).is_none() {
        let own = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "environment_only_forwards_allowlisted_names",
                "--nocapture",
            ])
            .env(SENTINEL, "synthetic-terminal-env-fixture")
            .output()
            .unwrap();
        assert!(
            own.status.success(),
            "{}",
            String::from_utf8_lossy(&own.stdout)
        );
        return;
    }
    let term = TerminalSession::launch(shell_script(
        r#"
        if [ "${FORMA_FIXTURE_TERMINAL_API_KEY+x}" ]; then printf 'env bad'; exit 99; fi
        printf 'env clean: %s\n' "${TERM}"
        test -n "${PATH}"
    "#,
    ))
    .unwrap();
    let mut text = String::new();
    assert!(await_exit(&term, &mut text).success());
    assert!(text.contains("env clean: dumb"));
}

#[test]
fn input_validation_cannot_launch_a_shell_or_resize_outside_limits() {
    assert_eq!(
        TerminalSize::new(0, 80).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        TerminalSize::new(40, 1025).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    match TerminalSession::launch(TerminalSpec::new("shell-from-project-path")) {
        Ok(_) => panic!("relative command must not launch"),
        Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidInput),
    }
    let absolute =
        TerminalSession::launch(TerminalSpec::new("/no-such-forma-terminal-executable")).unwrap();
    assert_eq!(absolute.wait().unwrap_err().kind(), io::ErrorKind::NotFound);
    // Capacity enforcement is checked in a separate process as other tests
    // use real sessions concurrently.
    let own = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "capacity_child", "--ignored"])
        .output()
        .unwrap();
    assert!(
        own.status.success(),
        "{}",
        String::from_utf8_lossy(&own.stdout)
    );
}

#[test]
#[ignore = "spawned in isolation by input_validation_cannot_launch_a_shell_or_resize_outside_limits"]
fn capacity_child() {
    let sessions: Vec<_> = (0..MAX_SESSIONS)
        .map(|_| TerminalSession::launch(shell_script("sleep 5")).unwrap())
        .collect();
    match TerminalSession::launch(shell_script("sleep 5")) {
        Ok(_) => panic!("capacity limit bypassed"),
        Err(e) => assert_eq!(e.kind(), io::ErrorKind::WouldBlock),
    }
    for term in &sessions {
        term.stop();
    }
    for term in sessions {
        assert!(term.wait().unwrap().stopped);
    }
    assert!(TerminalSession::launch(shell_script("exit 0"))
        .unwrap()
        .wait()
        .unwrap()
        .success());
}
