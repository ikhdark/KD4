//! Owns what a Java program or a Maven or Gradle build does.

use super::CommandClass as Class;
use crate::launch::arguments::runner_option_value_count;

pub(super) fn program_class(args: &[String]) -> Class {
    const TEST_RUNNERS: &[&str] = &[
        "org.junit.runner.JUnitCore", "org.junit.platform.console.ConsoleLauncher",
        "org.testng.TestNG", "junit.textui.TestRunner",
    ];
    if args.iter().any(|arg| TEST_RUNNERS.contains(&arg.as_str())) {
        Class::Tests
    } else if args.first().is_none_or(|arg| matches!(arg.as_str(), "-version" | "-help" | "-?")) {
        Class::Utility
    } else {
        Class::Run
    }
}

pub(super) fn build_class(binary: &str, args: &[String]) -> Class {
    let maven = matches!(binary, "mvn" | "mvnw");
    let informs = |arg: &String| {
        matches!(arg.as_str(), "-v" | "--dry-run") || !maven && arg == "-m"
    };
    if args.iter().any(informs) {
        return Class::Utility;
    }
    let skips_tests = if maven {
        args.iter().any(|arg| matches!(arg.trim_start_matches("-D"),
            "skipTests" | "skipTests=true" | "maven.test.skip" | "maven.test.skip=true"))
    } else {
        args.windows(2).any(|pair| matches!(pair[0].as_str(), "-x" | "--exclude-task")
            && pair[1].rsplit(':').next() == Some("test"))
    };
    let class = |task: &str| match if maven { maven_class(task) } else { gradle_class(task) } {
        Class::Tests if skips_tests => Class::Build,
        class => class,
    };
    // Without a task Gradle prints its help and Maven an error.
    task_names(binary, args).map(class).max().unwrap_or(Class::Utility)
}

fn maven_class(goal: &str) -> Class {
    match goal {
        "test" | "package" | "pre-integration-test" | "integration-test" | "post-integration-test"
        | "verify" | "install" | "deploy" => Class::Tests,
        "check" => Class::Checks,
        "java" | "run" => Class::Run,
        "clean" | "site" | "apply" | "format" => Class::Tooling,
        "tree" | "help" | "describe" | "effective-pom" => Class::Utility,
        "compile" | "process-classes" | "jar" | "war" | "single" | "repackage" => Class::Build,
        _ => Class::Compilation,
    }
}

fn gradle_class(task: &str) -> Class {
    let has = |part: &str| task.to_ascii_lowercase().contains(part);
    match task {
        "tasks" | "dependencies" | "projects" | "properties" | "help" => Class::Utility,
        "clean" | "wrapper" => Class::Tooling,
        "run" => Class::Run,
        "build" | "check" => Class::Tests,
        // The classes of the tests are nothing to start.
        _ if task == "testClasses" || task.starts_with("compileTest") => Class::Compilation,
        _ if task.ends_with("Classes") || matches!(task, "classes" | "jar" | "bootJar" | "shadowJar") => Class::Build,
        _ if task.starts_with("test") || task.ends_with("Test") => Class::Tests,
        _ if task.ends_with("Check") || has("lint") || has("detekt") || has("checkstyle") => Class::Checks,
        _ if task.starts_with("compile") || task.starts_with("assemble") || task.starts_with("bundle") => Class::Build,
        _ if task.ends_with("Apply") || task.starts_with("publish") || task.starts_with("install") => Class::Tooling,
        // `bootRun` or a task of the project's own.
        _ => Class::Run,
    }
}

/// The tasks of the command line, without the project or plugin in front of them.
fn task_names<'a>(binary: &'a str, args: &'a [String]) -> impl Iterator<Item = &'a str> {
    let mut args = args.iter();
    std::iter::from_fn(move || {
        loop {
            let argument = args.next()?.as_str();
            if !argument.starts_with('-') {
                return argument.rsplit(':').next();
            }
            for _ in 0..runner_option_value_count(binary, argument) {
                args.next()?;
            }
        }
    })
}
