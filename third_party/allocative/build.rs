/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RUSTC");
    rust_nightly();
}

fn rust_nightly() {
    let rustc = std::env::var_os("RUSTC").unwrap();
    let version = std::process::Command::new(&rustc)
        .arg("--version")
        .output()
        .unwrap();

    assert!(version.status.success());

    // Nightly output:
    // rustc 1.64.0-nightly (affe0d3a0 2022-08-05)
    // Stable output:
    // rustc 1.64.0 (a55dd71d5 2022-09-19)
    // Meta internal output:
    // rustc 1.64.0-dev

    let stdout = String::from_utf8(version.stdout).unwrap();
    assert!(stdout.contains("rustc"), "Sanity check");
    let nightly = stdout.contains("nightly") || stdout.contains("dev");
    if nightly {
        println!("cargo:rustc-cfg=rust_nightly");
        // Infallible can alias the never type. An additional trait impl is
        // valid only when the compiler considers the two types distinct.
        if distinct_never_type(&rustc) {
            println!("cargo:rustc-cfg=allocative_distinct_never_type");
        }
    }
}

fn distinct_never_type(rustc: &std::ffi::OsStr) -> bool {
    use std::io::Write;
    use std::process::Stdio;

    let metadata = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap())
        .join("allocative_never_type_probe.rmeta");
    let mut child = std::process::Command::new(rustc)
        .args(["--crate-name", "allocative_never_type_probe", "--crate-type=lib", "--emit=metadata", "-o"])
        .arg(metadata)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the never-type capability probe");
    child.stdin.take().unwrap().write_all(b"#![feature(never_type)]\ntrait Probe {}\nimpl Probe for ! {}\nimpl Probe for std::convert::Infallible {}\n")
        .expect("send the never-type capability probe");
    child.wait().expect("wait for the never-type capability probe").success()
}
