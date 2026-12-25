//! Owns the environment a unified exec command is launched with.

use std::collections::HashMap;

use crate::unified_exec::UnifiedExecContext;
use codex_protocol::config_types::ShellEnvironmentPolicy;
use codex_protocol::config_types::ShellEnvironmentPolicyInherit;
use codex_protocol::shell_environment::env_name_eq_ignore_case;
use crate::exec_env::CODEX_THREAD_ID_ENV_VAR;
use crate::exec_env::create_env;
use crate::exec_env::inject_permission_profile_env;
use crate::unified_exec::UnifiedExecProcessManager;

impl UnifiedExecContext {
    pub(crate) fn apply_env_overrides(&self, env: &mut HashMap<String, String>) {
        codex_protocol::shell_environment::apply_env_overlay(env, self.env_overrides.clone());
    }

    pub(crate) fn explicit_env_overrides(&self) -> HashMap<String, String> {
        let mut env = self
            .turn
            .config
            .permissions
            .shell_environment_policy
            .r#set
            .clone();
        self.apply_env_overrides(&mut env);
        env
    }
}

const UNIFIED_EXEC_ENV: [(&str, &str); 11] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    // Python ignores the locale variables on Windows and encodes piped stdio
    // with the ANSI code page; characters outside it raise UnicodeEncodeError.
    ("PYTHONUTF8", "1"),
    ("COLORTERM", ""),
    ("PAGER", UNIFIED_EXEC_PAGER),
    ("GIT_PAGER", UNIFIED_EXEC_PAGER),
    ("GH_PAGER", UNIFIED_EXEC_PAGER),
    ("CODEX_CI", "1"),
];

#[cfg(windows)]
// `more.com` interprets text and rewrites line endings. Copy the byte stream so
// pager-using commands preserve the same output as the Unix `cat` default.
// Encode `[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())`
// as UTF-16LE Base64 to avoid different quoting rules in cmd.exe and Git's sh.
const UNIFIED_EXEC_PAGER: &str = "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand WwBDAG8AbgBzAG8AbABlAF0AOgA6AE8AcABlAG4AUwB0AGEAbgBkAGEAcgBkAEkAbgBwAHUAdAAoACkALgBDAG8AcAB5AFQAbwAoAFsAQwBvAG4AcwBvAGwAZQBdADoAOgBPAHAAZQBuAFMAdABhAG4AZABhAHIAZABPAHUAdABwAHUAdAAoACkAKQA=";

#[cfg(not(windows))]
const UNIFIED_EXEC_PAGER: &str = "cat";

fn apply_unified_exec_env(
    mut env: HashMap<String, String>,
    policy: &ShellEnvironmentPolicy,
) -> HashMap<String, String> {
    if policy.inherit != ShellEnvironmentPolicyInherit::All {
        return env;
    }

    for (key, value) in UNIFIED_EXEC_ENV {
        if env
            .keys()
            .any(|existing_key| env_name_eq_ignore_case(existing_key, key))
            || policy.exclude.iter().any(|pattern| pattern.matches(key))
            || (!policy.include_only.is_empty()
                && !policy
                    .include_only
                    .iter()
                    .any(|pattern| pattern.matches(key)))
        {
            continue;
        }
        env.insert(key.to_string(), value.to_string());
    }
    env
}

fn build_unified_exec_environment(
    context: &UnifiedExecContext,
) -> HashMap<String, String> {
    let mut env = create_env(
        &context.turn.config.permissions.shell_environment_policy,
        /*thread_id*/ None,
    );
    // create_env has already folded the policy and inherited environment.
    if !context.env_overrides.is_empty() {
        context.apply_env_overrides(&mut env);
    }
    if cfg!(windows) {
        env.retain(|name, _| !env_name_eq_ignore_case(name, CODEX_THREAD_ID_ENV_VAR));
    }
    env.insert(
        CODEX_THREAD_ID_ENV_VAR.to_string(),
        context.session.thread_id.to_string(),
    );
    let active_permission_profile = context.turn.config.permissions.active_permission_profile();
    inject_permission_profile_env(&mut env, active_permission_profile.as_ref());
    apply_unified_exec_env(
        env,
        &context.turn.config.permissions.shell_environment_policy,
    )
}

impl UnifiedExecProcessManager {
    pub(crate) fn effective_environment(
        &self,
        context: &UnifiedExecContext,
    ) -> HashMap<String, String> {
        build_unified_exec_environment(context)
    }
}
