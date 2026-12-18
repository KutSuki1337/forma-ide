//! Explicit test fixture compiled to a native child executable by the suite.
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let mut args = env::args_os().skip(1);
    let verb = args.next().expect("fixture action");
    match verb.to_str().unwrap() {
        "emit" => {
            io::stdout().write_all(b"\x00\xFF\r\nstdout\n").unwrap();
            io::stderr().write_all(b"\xEF\xBB\xBFstderr!").unwrap();
            std::process::exit(17);
        }
        "args" => {
            let mut out = io::stdout().lock();
            for arg in args {
                let bytes = OsStr::new(&arg).as_encoded_bytes();
                out.write_all(&(bytes.len() as u32).to_le_bytes()).unwrap();
                out.write_all(bytes).unwrap();
            }
        }
        "cwd" => io::stdout()
            .write_all(&fs::read("build-input.txt").unwrap())
            .unwrap(),
        "flood" => {
            let mut out = io::stdout().lock();
            let mut err = io::stderr().lock();
            for _ in 0..256 {
                out.write_all(&[b'o'; 8192]).unwrap();
                err.write_all(&[b'e'; 8192]).unwrap();
            }
        }
        "stdin" => {
            let mut bytes = Vec::new();
            io::stdin().read_to_end(&mut bytes).unwrap();
            print!("{}", bytes.len());
        }
        "feed" => {
            // Fill both native pipes before reading stdin. A supervisor that
            // writes the entire input first would deadlock at this point.
            io::stdout().write_all(&[b'o'; 128 * 1024]).unwrap();
            io::stderr().write_all(&[b'e'; 128 * 1024]).unwrap();
            let mut input = Vec::new();
            io::stdin().read_to_end(&mut input).unwrap();
            io::stdout().write_all(&input).unwrap();
        }
        "reject-input" => {
            println!("input ignored");
            io::stdout().flush().unwrap();
        }
        "envcheck" => {
            let present = std::env::var_os("FORMA_FIXTURE_API_KEY").is_some();
            let path_present = std::env::var_os("PATH").is_some();
            print!("sentinel-present:{present};path-present:{path_present}");
        }
        "hold" => {
            println!("ready");
            io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(8));
        }
        "tree" | "orphan" => {
            // The child deliberately inherits both pipe writers.
            let marker = args.next().unwrap();
            let mut descendant = Command::new(env::current_exe().unwrap())
                .arg("leaf")
                .arg(&marker)
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            while !std::path::Path::new(&marker).exists() {
                assert!(Instant::now() < deadline, "leaf did not start");
                thread::sleep(Duration::from_millis(5));
            }
            if verb == "tree" {
                assert!(descendant.wait().unwrap().success());
            }
            // In orphan mode the live leaf is deliberately not waited for.
        }
        "leaf" => {
            fs::write(args.next().unwrap(), b"started").unwrap();
            println!("leaf-ready");
            io::stdout().flush().unwrap();
            thread::sleep(Duration::from_secs(8));
        }
        "panic" => panic!("controlled fixture failure"),
        _ => panic!("unknown fixture action"),
    }
}
