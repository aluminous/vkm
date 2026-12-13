//! Puts the right `memory.x` on the linker search path.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let script = if env::var_os("CARGO_FEATURE_BOOTLOADER").is_some() {
        "memory-bootloader.x"
    } else {
        "memory-probe.x"
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("memory.x"), fs::read(script).unwrap()).unwrap();
    println!("cargo::rustc-link-search={}", out.display());
    println!("cargo::rerun-if-changed=memory-probe.x");
    println!("cargo::rerun-if-changed=memory-bootloader.x");
    println!("cargo::rustc-link-arg-bins=--nmagic");
    println!("cargo::rustc-link-arg-bins=-Tlink.x");
    println!("cargo::rustc-link-arg-bins=-Tdefmt.x");
}
