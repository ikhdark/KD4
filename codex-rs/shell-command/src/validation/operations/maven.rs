//! Owns the test options of a Maven run.

use super::super::arguments::runner_option_value_count;

#[derive(Default)]
pub(super) struct MavenTestOptions {
    pub(super) listing: bool,
    pub(super) ignores_failures: bool,
    pub(super) skip_test_compilation: bool,
    pub(super) skip_unit_tests: bool,
}

pub(super) fn maven_test_options(args: &[String]) -> MavenTestOptions {
    let mut options = MavenTestOptions::default();
    let mut fail_never = false;
    let mut ignore_test_failures = false;
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        let property = match flag {
            "-D" | "--define" => inline.or_else(|| args.next()),
            _ if arg.starts_with("-D") => Some(&arg[2..]),
            _ => {
                options.listing |= matches!(flag, "--help" | "-h" | "--version" | "-v");
                fail_never |= matches!(flag, "--fail-never" | "-fn");
                if inline.is_none() {
                    for _ in 0..runner_option_value_count("mvn", flag) {
                        let _ = args.next();
                    }
                }
                continue;
            }
        };
        let Some(property) = property else { break; };
        // Bare definitions are true, and later user definitions replace earlier ones.
        let (name, value) = property.split_once('=').unwrap_or((property, "true"));
        let enabled = value.eq_ignore_ascii_case("true");
        match name {
            "maven.test.skip" => options.skip_test_compilation = enabled,
            "skipTests" => options.skip_unit_tests = enabled,
            "maven.test.failure.ignore" => ignore_test_failures = enabled,
            _ => {}
        }
    }
    options.ignores_failures = fail_never || ignore_test_failures;
    options
}

pub(in crate::validation) fn maven_may_run_integration_tests(task: &str) -> bool {
    matches!(task, "pre-integration-test" | "integration-test" | "post-integration-test"
        | "verify" | "install" | "deploy")
}
