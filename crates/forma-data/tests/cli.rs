use rusqlite::{Connection, OpenFlags};
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use tempfile::tempdir;

fn run(path: &Path, args: &[&str], stdin: Option<&[u8]>) -> std::io::Result<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forma-db"));
    cmd.arg(path.as_os_str()).args(args.iter().map(OsStr::new));
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes)?;
    }
    child.wait_with_output()
}
fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().replace("\r\n", "\n")
}
#[test]
fn actual_user_entry_point_reads_writes_and_rolls_back() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("local notes.sqlite");
    assert!(!run(&path, &["schema"], None)?.status.success());
    assert!(!path.exists());
    assert_eq!(ok(run(&path, &["create"], None)?), "created\n");
    assert!(!run(&path, &["create"], None)?.status.success());
    let script="CREATE TABLE note(id INTEGER PRIMARY KEY, val TEXT, b BLOB, n); INSERT INTO note VALUES(9223372036854775807,'Ош 北京',x'00FF',NULL);";
    assert_eq!(
        ok(run(&path, &["preview", "-"], Some(script.as_bytes()))?),
        "rolled back; statements=2; row_changes=1\n"
    );
    assert!(!ok(run(&path, &["schema"], None)?).contains("note"));
    assert_eq!(
        ok(run(&path, &["commit", "-"], Some(script.as_bytes()))?),
        "committed; statements=2; row_changes=1\n"
    );
    assert!(ok(run(&path, &["schema"], None)?).contains("\"note\""));
    assert_eq!(
        ok(run(&path, &["query", "SELECT id,val,b,n FROM note"], None)?),
        "id\tval\tb\tn\n9223372036854775807\t\"Ош 北京\"\tX'00FF'\tNULL\n"
    );
    assert!(!run(
        &path,
        &["commit", "DELETE FROM note; INSERT INTO missing VALUES(1)"],
        None
    )?
    .status
    .success());
    ok(run(
        &path,
        &["preview", "UPDATE note SET val='preview'"],
        None,
    )?);
    let independent = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        independent.query_row("SELECT val FROM note", [], |row| row.get::<_, String>(0))?,
        "Ош 北京"
    );
    Ok(())
}
