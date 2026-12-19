pub mod jetbrains_run;
pub mod vs_solution;
mod vscode_workspace;

pub use vscode_workspace::preview as preview_vscode;

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use std::io::{self, Read, Write};
use std::path::Path;

const MAX_IMPORT: u64 = 512 * 1024;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

fn preview_open_options() -> cap_std::fs::OpenOptions {
    let mut options = cap_std::fs::OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        // A selected path might have become a FIFO before the file was opened.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    options
}

fn read_bounded_preview(input: impl Read) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    input.take(MAX_IMPORT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_IMPORT {
        return Err(invalid("project preview exceeds 512 KiB"));
    }
    Ok(data)
}

fn read_preview_file(path: &Path) -> io::Result<Vec<u8>> {
    let options = preview_open_options();
    let file = cap_std::fs::File::open_ambient_with(path, &options, cap_std::ambient_authority())?;
    if !file.metadata()?.is_file() {
        return Err(invalid("expected a regular project metadata file"));
    }
    read_bounded_preview(file)
}

pub fn create_rust_cli(path: &Path) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|v| v.to_str())
        .ok_or_else(|| invalid("choose a new package directory name"))?;
    if name.len() > 48
        || !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        || matches!(name, "test" | "std" | "core" | "alloc")
    {
        return Err(invalid("invalid Cargo package name"));
    }
    std::fs::create_dir(path)?;
    let source = path.join("src");
    let manifest = path.join("Cargo.toml");
    let entry = source.join("main.rs");
    let mut created = Vec::new();
    let result = (|| {
        std::fs::create_dir(&source)?;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&manifest)?;
        created.push(&manifest);
        writeln!(
            f,
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\""
        )?;
        f.sync_all()?;
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&entry)?;
        created.push(&entry);
        f.write_all(
            br#"fn greeting(name: &str) -> String {
    format!("Hello, {name}!")
}

fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| "world".into());
    println!("{}", greeting(&name));
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets_the_selected_name() {
        assert_eq!(super::greeting("Forma"), "Hello, Forma!");
    }
}
"#,
        )?;
        f.sync_all()
    })();
    if result.is_err() {
        for file in created.into_iter().rev() {
            let _ = std::fs::remove_file(file);
        }
        let _ = std::fs::remove_dir(source);
        let _ = std::fs::remove_dir(path);
    }
    result
}
