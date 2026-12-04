use std::path::Path;

#[test]
fn version_cmp() {
    use super::version::Version;
    let v123 = Version::new(1, 2, 3);

    assert!(Version::new(1, 0, 0) < v123);
    assert!(Version::new(1, 2, 2) < v123);
    assert!(Version::new(1, 2, 3) == v123);
    assert!(Version::new(1, 2, 4) > v123);
    assert!(Version::new(1, 10, 0) > v123);
    assert!(Version::new(2, 0, 0) > v123);
}

#[test]
fn dir_does_not_contain_target() {
    assert!(!super::dir_contains_target(
        &Some("x86_64-unknown-linux-gnu".into()),
        Path::new("/project/target/debug/build/project-ea75983148559682/out"),
        None,
    ));
}

#[test]
fn dir_does_contain_target() {
    assert!(super::dir_contains_target(
        &Some("x86_64-unknown-linux-gnu".into()),
        Path::new(
            "/project/target/x86_64-unknown-linux-gnu/debug/build/project-0147aca016480b9d/out"
        ),
        None,
    ));
}

#[test]
fn dir_does_not_contain_target_with_custom_target_dir() {
    assert!(!super::dir_contains_target(
        &Some("x86_64-unknown-linux-gnu".into()),
        Path::new("/project/custom/debug/build/project-ea75983148559682/out"),
        Some("custom".into()),
    ));
}

#[test]
fn dir_does_contain_target_with_custom_target_dir() {
    assert!(super::dir_contains_target(
        &Some("x86_64-unknown-linux-gnu".into()),
        Path::new(
            "/project/custom/x86_64-unknown-linux-gnu/debug/build/project-0147aca016480b9d/out"
        ),
        Some("custom".into()),
    ));
}

#[test]
fn dir_does_not_match_target_substrings() {
    let target = Some("x86_64-pc-windows-msvc".into());
    for path in &[
        "/project/not-target/x86_64-pc-windows-msvc/debug/out",
        "/project/target/x86_64-pc-windows-msvc-custom/debug/out",
    ] {
        assert!(!super::dir_contains_target(&target, Path::new(path), None));
    }
}

#[cfg(windows)]
mod windows {
    use std::env;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::process::{self, Command, Stdio};
    use std::thread;
    use std::time::Duration;

    use super::super::{new_uuid, write_probe_and_wait, AutoCfg, Version};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = env::temp_dir().join(format!("autocfg-tests-{:016x}", new_uuid()));
            fs::create_dir(&path).unwrap();
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn compiler_stops_reading_stdin() {
        // Exercise both a child exiting early and one that would remain alive
        // after pipe failure if the probe only dropped its Child.
        for mode in &["exited", "live"] {
            let mut child = Command::new(env::current_exe().unwrap())
                .args(&["--exact", "tests::windows::compiler_stdin_child"])
                .env("AUTOCFG_TEST_STDIN_CHILD", mode)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let input = " ".repeat(1024 * 1024);
            let result = write_probe_and_wait(&mut child, format_args!("{}", input));
            let status = child.try_wait().unwrap();

            // On a regression, only clean up this test's own child.
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let error = format!("{:?}", result.unwrap_err());
            assert!(error.contains("Io") && error.contains("BrokenPipe"), "{}", error);
            assert!(status.is_some(), "compiler still running after {}", mode);
        }
    }

    #[test]
    fn compiler_stdin_child() {
        match env::var("AUTOCFG_TEST_STDIN_CHILD").as_ref().map(|s| &s[..]) {
            Ok("exited") => process::exit(47),
            Ok("live") => {
                #[link(name = "kernel32")]
                extern "system" {
                    fn GetStdHandle(id: u32) -> *mut std::ffi::c_void;
                    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                }

                // This is the disposable fixture process's inherited read end.
                assert_ne!(unsafe { CloseHandle(GetStdHandle(-10i32 as u32)) }, 0);
                thread::sleep(Duration::from_secs(15));
                process::exit(48);
            }
            _ => {}
        }
    }

    #[test]
    fn real_compiler_and_wrappers() {
        let temp = TempDir::new();
        let fixture_source = temp.0.join("compiler_fixture.rs");
        let outer = temp.0.join("outer.exe");
        let inner = temp.0.join("inner.exe");
        let rustc = env::var_os("AUTOCFG_TEST_RUSTC").unwrap_or_else(|| "rustc".into());
        let log = temp.0.join("wrappers.log");
        let mut source = fs::File::create(&fixture_source).unwrap();
        source.write_all(include_str!("test_compiler.rs").as_bytes()).unwrap();
        drop(source);
        let status = Command::new(&rustc)
            .arg(&fixture_source)
            .arg("-o")
            .arg(&outer)
            .status()
            .unwrap();
        assert!(status.success());
        fs::copy(&outer, &inner).unwrap();

        let error = Version::from_command(&mut Command::new(&outer).arg("version-fail"))
            .unwrap_err();
        let error = format!("{}", error);
        assert!(error.contains("42") && error.contains("fixture: toolchain unavailable"), "{}", error);

        let status = Command::new(env::current_exe().unwrap())
            .args(&["--exact", "tests::windows::real_compiler_child", "--nocapture"])
            .env("AUTOCFG_TEST_COMPILER_CHILD", &temp.0)
            .env("AUTOCFG_TEST_WRAPPER_LOG", &log)
            .env("RUSTC", &rustc)
            .env("RUSTC_WRAPPER", &outer)
            .env("RUSTC_WORKSPACE_WRAPPER", &inner)
            .env("TARGET", "x86_64-pc-windows-msvc")
            .env("CARGO_ENCODED_RUSTFLAGS", "-Fmissing_docs")
            .status()
            .unwrap();
        assert!(status.success());

        let mut trace = String::new();
        fs::File::open(log).unwrap().read_to_string(&mut trace).unwrap();
        let mut events = trace.lines();
        assert_eq!(events.next(), Some("outer rejected nested version"));
        assert_eq!(events.next(), Some("outer version"));
        assert_eq!(events.next(), Some("outer compile"));
        assert_eq!(events.next(), Some("inner compile"));
        let (mut outer_compiles, mut inner_compiles) = (1, 1);
        let (mut fallback_rejections, mut fallback_successes) = (0, 0);
        assert!(events.all(|event| match event {
            "outer compile" => {
                outer_compiles += 1;
                true
            }
            "inner compile" => {
                inner_compiles += 1;
                true
            }
            "outer rejected nested version" => {
                fallback_rejections += 1;
                true
            }
            "outer version" => {
                fallback_successes += 1;
                true
            }
            _ => false,
        }));
        assert_eq!(outer_compiles, inner_compiles);
        assert!(outer_compiles > 10);
        assert_eq!(fallback_rejections, 2);
        assert_eq!(fallback_successes, 2);
    }

    #[test]
    fn real_compiler_child() {
        let base = match env::var_os("AUTOCFG_TEST_COMPILER_CHILD") {
            Some(path) => PathBuf::from(path),
            None => return,
        };
        let out = base.join("readonly probe path");
        fs::create_dir(&out).unwrap();
        let mut permissions = fs::metadata(&out).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&out, permissions).unwrap();
        assert!(fs::metadata(&out).unwrap().permissions().readonly());

        let unrelated = out.join("autocfg_unrelated.ll");
        fs::File::create(&unrelated).unwrap().write_all(b"unrelated").unwrap();
        let mut ac = AutoCfg::with_dir(&out).unwrap();
        assert!(!ac.no_std());
        assert!(ac.probe_sysroot_crate("std"));
        assert!(ac.probe_type("u32"));
        assert!(ac.probe_path("std::vec::Vec"));
        assert!(ac.probe_trait("std::fmt::Debug"));
        assert!(ac.probe_expression("1"));
        assert!(ac.probe_constant("Vec::<u8>::new()"));
        assert!(ac.probe_constant("String::new()"));
        assert!(!ac.probe_constant("std::time::SystemTime::now()"));
        assert!(ac.probe_raw("//! A documented raw probe.\n//! Payload.").is_ok());
        assert!(ac.probe_raw("pub fn undocumented() {}").is_err());

        let actual_version = ac.rustc_version.clone();
        ac.rustc_version = Version::new(1, 31, 0);
        assert!(ac.probe_constant("1u32"));
        assert!(!ac.probe_constant("Vec::<u8>::new()"));
        ac.rustc_version = actual_version;
        ac.set_no_std(true);
        assert!(ac.probe_constant("1u32")); // rustc default edition
        ac.set_edition(Some("2021".to_string()));
        assert!(ac.probe_constant("1u32"));

        // Exercise independent output-changing flags and combined emit kinds.
        // Keep the flag path local to this process; other unit tests need no env changes.
        let mut ongoing = Vec::new();
        for flag in &["-Cextra-filename=-audit", "--emit=metadata", "--emit=metadata,llvm-ir,dep-info"] {
            let mut ac = ac.clone();
            ac.rustflags.push(flag.to_string());
            ongoing.push(thread::spawn(move || {
                assert!(ac.probe_type("u16"));
                assert!(ac.probe_raw("//! Docs.\nfn broken -> bad").is_err());
            }));
        }
        for join in ongoing {
            join.join().unwrap();
        }

        // Explicit output is user-directed and is never deleted by autocfg.
        let explicit = base.join("explicit.rmeta");
        ac.rustflags.push(format!("--emit=metadata={}", explicit.display()));
        assert!(ac.probe_type("u8"));
        assert!(fs::metadata(explicit).unwrap().len() > 0);

        let entries: Vec<OsString> = fs::read_dir(&out).unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from(unrelated.file_name().unwrap())]);
        let mut bytes = Vec::new();
        fs::File::open(&unrelated).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"unrelated");
        assert!(AutoCfg::with_dir(&unrelated).is_err());
        assert!(AutoCfg::with_dir(out.join("missing")).is_err());
        let mut permissions = fs::metadata(&out).unwrap().permissions();
        permissions.set_readonly(false);
        fs::set_permissions(&out, permissions).unwrap();
    }
}
