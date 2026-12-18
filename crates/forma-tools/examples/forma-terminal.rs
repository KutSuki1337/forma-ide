fn main() -> std::io::Result<std::process::ExitCode> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    forma_tools::terminal::cli(&args)
}
