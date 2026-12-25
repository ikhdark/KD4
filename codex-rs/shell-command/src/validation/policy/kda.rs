//! Owns the policy for the KDA tool.

use crate::validation::MAX_WRAPPER_DEPTH;
use crate::validation::policy::ValidationPolicyClassification;
use crate::validation::policy::combine_policy_classifications;

pub(in crate::validation::policy) fn policy_kda(mut args: &[String]) -> ValidationPolicyClassification {
    use ValidationPolicyClassification as Policy;
    // Cargo's external-subcommand transport repeats the subcommand name.
    if args.first().is_some_and(|arg| arg == "kda") { args = &args[1..]; }
    // KDA dispatches the standalone help form before entering a gate. Do not
    // promote mixed invocations or values that merely contain a help flag.
    let help = |flag: &String| matches!(flag.as_str(), "-h" | "--help");
    if matches!(args, [flag] if help(flag))
        || matches!(args, [command, flag] if command == "gate" && help(flag))
    {
        return Policy::ReadOnly;
    }
    // Keep documented discovery out of the validation-attempt budget. Other
    // operations are classified by their own workload, not an unrestricted alias.
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "lints" | "explain" | "config-schema")) {
        return Policy::ReadOnly;
    }
    if args.first().is_some_and(|arg| arg == "op") {
        if is_kda_static_gate(&args[1..]) {
            return Policy::Checks;
        }
        let json = args.windows(2).find(|pair| pair[0] == "--json").map(|pair| pair[1].as_str())
            .or_else(|| args.iter().find_map(|arg| arg.strip_prefix("--json=")));
        if let Some(policy) = json.and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|request| policy_kda_request(&request, 0))
        {
            return policy;
        }
    }
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "test" | "tests" | "suite")) { return Policy::Tests; }
    if args.first().is_some_and(|arg| matches!(arg.as_str(), "check" | "lint" | "gate" | "validate")) { return Policy::Checks; }
    Policy::Tooling
}

/// Admit only a single, inspectable KDA source analysis gate as tooling.
/// Other gates keep their check classification.
fn is_kda_static_gate(args: &[String]) -> bool {
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut inline = None;
    for pair in pairs {
        let slot = match pair[0].as_str() {
            "--json" => {
                inline = Some(pair[1].as_str());
                "--json"
            }
            "--jobs" | "-j" => "--jobs",
            option @ ("--root" | "--deadline-ms" | "--progress" | "--format") => option,
            // Files, stdin servers, and future switches are not this workflow.
            _ => return false,
        };
        if !seen.insert(slot) {
            return false;
        }
    }
    let Some(request) = inline.and_then(|json| {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json).ok()
    }) else {
        return false;
    };
    if request.get("op").and_then(serde_json::Value::as_str) != Some("gate")
        || !request.get("execute_workspace").is_none_or(|value| value.as_bool() == Some(false))
    {
        return false;
    }
    if !request.contains_key("project") {
        // KDA's Rust op gate disables workspace execution by default and
        // forces every selected profile to Safe, even for all_profiles.
        return request.keys().all(|key| matches!(key.as_str(),
            "op" | "execute_workspace" | "all_profiles" | "profile"))
            && request.get("all_profiles").is_none_or(serde_json::Value::is_boolean);
    }
    if !request.keys().all(|key| matches!(key.as_str(),
        "op" | "project" | "root" | "expected_contract" | "execute_workspace"
            | "all_profiles" | "profile" | "rules"))
        || !request.get("all_profiles").is_none_or(|value| value.as_bool() == Some(false))
    {
        return false;
    }
    request.get("project").and_then(serde_json::Value::as_str).is_some_and(|path| {
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
        matches!(name.as_str(), "tsconfig.json" | "jsconfig.json" | "pyproject.toml")
            || std::path::Path::new(&name).extension().is_some_and(|extension| extension == "py")
    })
}

/// Composite KDA requests execute their nested operations, so classify those
/// too; a plan-only batch lists its steps without running them.
fn policy_kda_request(request: &serde_json::Value, depth: usize,
) -> Option<ValidationPolicyClassification> {
    use ValidationPolicyClassification as Policy;
    let op = request.get("op")?.as_str()?;
    let own = match op {
        "status" | "catalog" => Policy::ReadOnly,
        "test" | "tests" | "suite" => Policy::Tests,
        "gate" | "check" | "lint" | "validate" => Policy::Checks,
        _ => Policy::Tooling,
    };
    let nested: Vec<&serde_json::Value> = match op {
        "batch" if request.get("plan_only") != Some(&serde_json::Value::Bool(true)) => request
            .get("steps")
            .and_then(serde_json::Value::as_array)
            .map(|steps| steps.iter().collect())
            .unwrap_or_default(),
        "run" => request.get("request").into_iter().collect(),
        _ => Vec::new(),
    };
    Some(combine_policy_classifications(std::iter::once(own).chain(nested.into_iter().map(|step| {
        if depth >= MAX_WRAPPER_DEPTH {
            return Policy::Restricted;
        }
        policy_kda_request(step, depth + 1).unwrap_or(Policy::Restricted)
    }),
    )))
}
