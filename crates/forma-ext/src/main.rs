use std::ffi::OsStr;
use std::io;
use std::process::ExitCode;

fn run() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let info = match args.as_slice() {
        [cmd] if cmd == OsStr::new("--help") => {
            println!(
                "forma-ext verify PACKAGE_DIR\nforma-ext stage PACKAGE_DIR EXISTING_LOCAL_REGISTRY\nforma-ext list LOCAL_REGISTRY"
            );
            return Ok(());
        }
        [cmd, registry] if cmd == OsStr::new("list") => {
            println!(
                "{}",
                serde_json::to_string(&forma_ext::catalog(registry)?).map_err(io::Error::other)?
            );
            return Ok(());
        }
        [cmd, package] if cmd == OsStr::new("verify") => forma_ext::verify(package)?,
        [cmd, package, registry] if cmd == OsStr::new("stage") => {
            forma_ext::stage(package, registry)?
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid usage (see --help)",
            ))
        }
    };
    println!(
        "{}",
        serde_json::to_string(&info).map_err(io::Error::other)?
    );
    Ok(())
}

fn main() -> ExitCode {
    if let Err(e) = run() {
        if matches!(
            e.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        ) {
            eprintln!("forma-ext: {e}");
        } else {
            eprintln!("forma-ext: local operation failed ({:?})", e.kind());
        }
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
