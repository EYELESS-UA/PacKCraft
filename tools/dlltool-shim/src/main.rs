//! Minimal `dlltool` replacement for the `x86_64-pc-windows-gnu` toolchain.
//!
//! rustc calls `dlltool -d <def> -D <dll> -l <lib> -m <machine> ...` to create
//! import libraries for `raw-dylib` imports (windows-link, getrandom, ...).
//! The real GNU dlltool shells out to `as.exe`, which is not shipped by rustup.
//! `rust-lld -flavor link /def:...` with no input objects writes an import
//! library directly, and GNU ld understands that (ILF) format.

use std::env;
use std::path::PathBuf;
use std::process::{exit, Command};

fn main() {
    let mut def = None;
    let mut dll = None;
    let mut lib = None;
    let mut machine = "x64".to_string();

    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-d" | "--input-def" => def = args.next(),
            "-D" | "--dllname" => dll = args.next(),
            "-l" | "--output-lib" => lib = args.next(),
            "-m" | "--machine" => {
                if let Some(m) = args.next() {
                    machine = match m.as_str() {
                        "i386" => "x86",
                        "arm64" | "aarch64" => "arm64",
                        _ => "x64",
                    }
                    .to_string();
                }
            }
            "--temp-prefix" => {
                args.next();
            }
            _ => {}
        }
    }

    let (Some(def), Some(lib)) = (def, lib) else {
        eprintln!("dlltool-shim: -d <def> and -l <lib> are required");
        exit(2);
    };

    let lld = find_lld();
    let mut cmd = Command::new(&lld);
    cmd.args(["-flavor", "link"])
        .arg(format!("/def:{def}"))
        .arg(format!("/implib:{lib}"))
        .arg(format!("/machine:{machine}"));
    if let Some(dll) = dll {
        cmd.arg(format!("/out:{dll}"));
    }
    match cmd.status() {
        Ok(s) => exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("dlltool-shim: cannot run {}: {e}", lld.display());
            exit(1);
        }
    }
}

fn find_lld() -> PathBuf {
    if let Some(p) = env::var_os("DLLTOOL_SHIM_LLD") {
        return PathBuf::from(p);
    }
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| PathBuf::from(s.trim()));
    let host = env::var("DLLTOOL_SHIM_HOST").unwrap_or_else(|_| "x86_64-pc-windows-gnu".into());
    match sysroot {
        Some(root) => root.join("lib/rustlib").join(host).join("bin/rust-lld.exe"),
        None => PathBuf::from("rust-lld.exe"),
    }
}
