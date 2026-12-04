// A disposable native Windows rustc stand-in for the package regression tests.
use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::process::{self, Command};

fn main() {
    let mut args = env::args_os();
    let _ = args.next();
    let compiler = args.next().unwrap();
    if compiler == "version-fail" {
        let _ = writeln!(&mut std::io::stderr(), "fixture: toolchain unavailable");
        process::exit(42);
    }

    let args: Vec<_> = args.collect();
    let exe = env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_str().unwrap();
    let version = args.iter().any(|arg| arg == "--version");
    let reject = version && Path::new(&compiler).file_stem().unwrap() == "inner";
    let operation = if reject {
        "rejected nested version"
    } else if version {
        "version"
    } else {
        "compile"
    };
    // Each line is a single append so concurrent probe invocations cannot
    // interleave their line contents.
    let mut log = OpenOptions::new().create(true).append(true)
        .open(env::var_os("AUTOCFG_TEST_WRAPPER_LOG").unwrap()).unwrap();
    log.write_all(format!("{} {}\n", name, operation).as_bytes()).unwrap();
    drop(log);
    if reject {
        process::exit(41);
    }
    let status = Command::new(compiler).args(&args).status().unwrap();
    process::exit(status.code().unwrap_or(1));
}
