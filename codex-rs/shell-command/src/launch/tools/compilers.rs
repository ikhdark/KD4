//! Owns whether a compiler or bundler leaves something to start.

use super::CommandClass as Class;

/// They put their outputs beside the sources or wherever an option says.
pub(super) const COMPILERS: &[&str] = &[
    "rustc", "rustdoc", "javac", "kotlinc", "scalac", "swiftc", "cl", "cc", "c++", "gcc", "g++",
    "clang", "clang++", "clang-cl", "csc", "fsc", "msbuild", "esbuild", "rollup", "rspack", "tsup",
    "webpack",
];
const C_COMPILERS: &[&str] = &["cl", "cc", "c++", "gcc", "g++", "clang", "clang++", "clang-cl"];

pub(super) fn class(binary: &str, args: &[String]) -> Class {
    let has = |flags: &[&str]| args.iter().any(|arg| flags.contains(&arg.as_str()));
    if binary == "rustc" && (has(&["-V", "-vV", "-Vv", "--explain"]) || args.iter().any(|arg| arg.starts_with("--print"))) {
        return Class::Utility;
    }
    if binary == "rustc" && has(&["--test"]) {
        return Class::Tests;
    }
    let checks = has(&["-fsyntax-only", "-typecheck", "/Zs", "-Zs", "--emit=metadata"])
        || args.windows(2).any(|pair| pair[0] == "--emit" && pair[1] == "metadata");
    // An object file, assembly or preprocessed source is nothing to start.
    let stops_early = C_COMPILERS.contains(&binary) && has(&["-c", "/c", "-S", "-E", "/E", "/P"]);
    if binary == "rustdoc" || checks || stops_early { Class::Compilation } else { Class::Build }
}
