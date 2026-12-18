use std::process::ExitCode;

fn run() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--help" {
        println!("forma-search ROOT LITERAL");
        return Ok(());
    }
    let [root, needle] = args.as_slice() else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let needle = needle.to_str().ok_or(std::io::ErrorKind::InvalidInput)?;
    let found = forma_search::search(root, needle)?;
    println!(
        "{}",
        serde_json::to_string(&found).map_err(std::io::Error::other)?
    );
    Ok(())
}

fn main() -> ExitCode {
    if let Err(e) = run() {
        // Never print a target path, matched line or a supplied literal.
        eprintln!(
            "forma-search: local search failed ({:?}); see --help",
            e.kind()
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
