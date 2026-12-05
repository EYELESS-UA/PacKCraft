//! `ld` replacement placed in a directory passed to gcc with `-B`: forwards the
//! GNU-style link command to `rust-lld -flavor gnu` (MinGW mode via `-m i386pep`).
//!
//! GNU ld mis-links programs that mix short (MSVC-style) import libraries with
//! GNU import libraries for the same DLL; lld handles both correctly.

use std::env;
use std::path::PathBuf;
use std::process::{exit, Command};

fn main() {
    let lld = env::var_os("DLLTOOL_SHIM_LLD")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("rust-lld.exe"));
    let args: Vec<String> = env::args()
        .skip(1)
        .filter(|a| !a.starts_with("-fuse-ld=") && a != "-plugin" && !a.starts_with("-plugin-opt"))
        .collect();
    match Command::new(&lld).args(["-flavor", "gnu"]).args(&args).status() {
        Ok(s) => exit(s.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("ld-shim: cannot run {}: {e}", lld.display());
            exit(1);
        }
    }
}
