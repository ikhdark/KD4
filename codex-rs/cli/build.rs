//! Embeds the Windows manifest, which selects the process heap.

const MANIFEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "\\codex.manifest");

fn main() {
    println!("cargo:rerun-if-changed=codex.manifest");
    println!("cargo:rustc-link-arg-bin=codex=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bin=codex=/MANIFESTINPUT:{MANIFEST}");
}
