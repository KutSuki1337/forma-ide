use serde::Serialize;
use std::{
    io::{self, Read, Write},
    process::ExitCode,
};

#[derive(Serialize)]
struct Frame {
    format: &'static str,
    version: u8,
    #[serde(flatten)]
    scan: forma_search::Search,
}

fn read_literal<R: Read>(source: R) -> io::Result<String> {
    let cap = forma_search::MAX_LITERAL_BYTES;
    let mut raw = Vec::new();
    source.take((cap + 1) as u64).read_to_end(&mut raw)?;
    if raw.is_empty() || raw.len() > cap || raw.iter().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    String::from_utf8(raw).map_err(|_| io::ErrorKind::InvalidInput.into())
}
fn emit(value: &impl Serialize) -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    serde_json::to_writer(&mut out, value).map_err(io::Error::other)?;
    out.write_all(b"\n")?;
    out.flush()
}
fn run() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--help" {
        println!("forma-search ROOT LITERAL\nforma-search --literal-stdin ABSOLUTE_ROOT (exact UTF-8 bytes, 1..1024; close stdin; no newline)");
        return Ok(());
    }
    let [first, second] = args.as_slice() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if first == "--literal-stdin" {
        let literal = read_literal(io::stdin().lock())?;
        let scan = forma_search::search_absolute_nofollow(second, &literal)?;
        emit(&Frame {
            format: "forma-project-literal-search",
            version: 1,
            scan,
        })
    } else {
        let needle = second.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let found = forma_search::search(first, needle)?;
        println!(
            "{}",
            serde_json::to_string(&found).map_err(io::Error::other)?
        );
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdin_is_exact_and_bounded_not_a_line_reader() {
        assert_eq!(read_literal(" λ  ".as_bytes()).unwrap(), " λ  ");
        let full = "é".repeat(512);
        assert_eq!(read_literal(full.as_bytes()).unwrap(), full);
        for bad in [
            b"".as_slice(),
            b"x\ny",
            b"x\r",
            b"x\0",
            b"\xEF",
            &[b'x'; 1025],
        ] {
            assert_eq!(
                read_literal(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
