//! Compiles `helper/fcvm_ready.rs` into the static binary `src/ready.rs` embeds.

use std::path::PathBuf;
use std::process::Command;

const SOURCE: &str = "helper/fcvm_ready.rs";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={SOURCE}");
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("cargo sets {name}"));
    let target = var("TARGET");
    let mut rustc = Command::new(var("RUSTC"));
    rustc
        .args(["--edition", "2021", "--crate-type", "bin"])
        .args(["--crate-name", "fcvm_ready", "--target", &target])
        .args(["-C", "opt-level=z", "-C", "lto", "-C", "codegen-units=1"])
        .args(["-C", "panic=abort", "-C", "strip=symbols"])
        // It runs inside any container, with whatever libc that has or none.
        .args(["-C", "target-feature=+crt-static"]);
    // rustc ships the musl libraries, and its own linker links them for either
    // architecture, so a check of the other one needs no cross compiler.
    match std::env::var("RUSTC_LINKER") {
        Ok(linker) => {
            rustc.arg("-C").arg(format!("linker={linker}"));
        }
        Err(_) if target.ends_with("-musl") => {
            rustc.args(["-C", "linker=rust-lld"]);
        }
        Err(_) => {}
    }
    let out = PathBuf::from(var("OUT_DIR")).join("fcvm-ready");
    let status = rustc
        .arg("-o")
        .arg(&out)
        .arg(SOURCE)
        .status()
        .expect("running rustc for fcvm-ready");
    assert!(status.success(), "compiling {SOURCE} failed: {status}");
}
