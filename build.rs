//! Assemble src/host_call.s (tl_host_call, tl_host_call_fp,
//! tl_imp_trampoline) with clang and link the object into the crate.
//! Mirrors the old Makefile.am `host_call.o` rule argument-for-argument
//! (minus warning flags, which do not apply to assembly).

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn sdk_path() -> String {
    if let Ok(sdk) = env::var("SDKROOT") {
        if !sdk.is_empty() {
            return sdk;
        }
    }
    if let Ok(sdk) = env::var("SDK") {
        if !sdk.is_empty() {
            return sdk;
        }
    }
    let out = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()
        .expect("failed to run xcrun --show-sdk-path");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest_dir.join("src/host_call.s");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let obj = out_dir.join("host_call.o");
    let sdk = sdk_path();
    println!("cargo:rerun-if-changed={}", src.display());
    let status = Command::new("clang")
        .args([
            "-arch",
            "x86_64",
            "-isysroot",
            &sdk,
            "-c",
            src.to_str().unwrap(),
            "-o",
            obj.to_str().unwrap(),
        ])
        .status()
        .expect("failed to run clang for host_call.s");
    assert!(status.success(), "clang failed to assemble host_call.s");
    println!("cargo:rustc-link-arg={}", obj.display());
}
