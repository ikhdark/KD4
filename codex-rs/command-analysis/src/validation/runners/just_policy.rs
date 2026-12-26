//! Checks authenticated Just recipes for policy-only runner declarations.

use codex_shell_command::validation::{RepositoryRunner, ValidationOperation};

// Keep the bodies paired so mixed recipe versions are not recognized.
const WATCH_RECIPE_BODIES: [(&str, &str); 2] = [
    (
        r#"    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane "{{ package }}" --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- just _watch-lane-reserved "{{ package }}" @($args | Select-Object -Skip 2); exit $LASTEXITCODE"#,
        r#"    $forwarded_args = @($args | Select-Object -Skip 2); $target_dir = $env:CODEX_CARGO_LANE_TARGET_DIR; Remove-Item Env:CODEX_CARGO_LANE_TARGET_DIR -ErrorAction SilentlyContinue; if ([string]::IsNullOrWhiteSpace($target_dir)) { throw "missing Cargo lane reservation" }; $env:CARGO_TARGET_DIR = $target_dir; cargo watch -x "check -p {{ package }}" @forwarded_args; exit $LASTEXITCODE"#,
    ),
    (
        r#"    @python (Join-Path $env:KD4_JUST_ROOT "scripts\build\rust_build_status.py") run-lane --lane $args[1] --warm-wait-seconds "{{ rust_validation_wait_seconds }}" -- just _watch-lane-reserved $args[1] @($args | Select-Object -Skip 2); exit $LASTEXITCODE"#,
        r#"    $forwarded_args = @($args | Select-Object -Skip 2); $target_dir = $env:CODEX_CARGO_LANE_TARGET_DIR; Remove-Item Env:CODEX_CARGO_LANE_TARGET_DIR -ErrorAction SilentlyContinue; if ([string]::IsNullOrWhiteSpace($target_dir)) { throw "missing Cargo lane reservation" }; $env:CARGO_TARGET_DIR = $target_dir; cargo watch -x "check -p $($args[1])" @forwarded_args; exit $LASTEXITCODE"#,
    ),
];
const PERF: &str = r#"    $forwarded_args = @($args | Select-Object -Skip 1); & (Join-Path $env:KD4_JUST_ROOT "scripts\build\invoke-rust-perf-env.ps1") -CargoTargetLane "perf" -WorkingDirectory (Join-Path $env:KD4_JUST_ROOT "codex-rs") -ProgramArgs $forwarded_args; exit $LASTEXITCODE"#;

fn has_recipe(source: &str, signature: &str, body: &str) -> bool {
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.next() {
        if line == "[windows]"
            && lines.peek() == Some(&signature)
            && lines.next().is_some()
            && lines.next() == Some(body)
            && lines.peek().is_none_or(|line| line.is_empty() || !line.starts_with(char::is_whitespace))
        {
            return true;
        }
    }
    false
}

/// The caller has already matched the current selected, nonsymlinked Justfile
/// to HEAD. Exact bodies authorize refusal analysis, not build/receipt proof.
pub(super) fn add_policy_runners(source: &str, runners: &mut Vec<RepositoryRunner>) {
    const ROOT_BINDING: &str = "export KD4_JUST_ROOT := justfile_directory()";
    if !source.lines().any(|line| line == ROOT_BINDING) {
        return;
    }
    if WATCH_RECIPE_BODIES.iter().any(|&(watch, reserved)| {
        has_recipe(source, "watch-lane package *args:", watch)
            && has_recipe(source, "_watch-lane-reserved package *args:", reserved)
    }) && let Some(mut watch) = runners.iter().find(|runner| {
            runner.is_rust_build_status() && runner.operations.contains(&ValidationOperation::Check)
                && runner.matches("just", &["check-lane".into(), "package".into()])
        }).cloned()
    {
        watch.prefixes = vec![vec!["watch-lane".into()], vec!["_watch-lane-reserved".into()]];
        watch.admission_runner = None;
        watch.receipt_runner = None;
        runners.push(watch);
    }
    if has_recipe(source, "rust-perf-env *args:", PERF)
        && let Some(mut perf) = runners.iter().find(|runner| {
            runner.is_rust_build_status() && runner.passthrough_args == Some(2)
                && runner.matches("just", &["cargo-lane".into(), "auto".into()])
        }).cloned()
    {
        perf.prefixes = vec![vec!["rust-perf-env".into()]];
        perf.passthrough_args = Some(1);
        perf.admission_runner = None;
        runners.push(perf);
    }
}
