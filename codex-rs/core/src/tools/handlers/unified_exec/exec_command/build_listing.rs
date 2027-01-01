//! Owns answering a command that lists build processes with the builds that KD4 itself started here.

use std::sync::LazyLock;

use regex_lite::Regex;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_context::TurnEnvironment;
use crate::unified_exec::process_manager::checkout_build::Scope;

const LISTED_BUILDS: &str =
    "KD4 sessions have these builds running in this checkout, which a process list cannot attribute:";
const WAIT_FOR_BUILDS: &str = concat!(
    "If your work needs one of them to finish, wait with ",
    r#"tools.manage_process({operation:"wait",arguments:{checkout_build:"wait",timeout_ms:300000}}) "#,
    "instead of listing processes again. Otherwise continue.",
);

#[expect(clippy::expect_used, reason = "the patterns are fixed source literals, not runtime input")]
fn lists_builds(command: &str) -> bool {
    static LISTING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:Get-Process|gps|Win32_Process|tasklist)\b").expect("valid listing pattern")
    });
    static BUILD_TOOL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\b(?:cargo|cargo-real|rustc|lld-link|link|msbuild|cl|tsc|esbuild)(?:\.exe)?\b")
            .expect("valid build tool pattern")
    });
    LISTING.is_match(command) && BUILD_TOOL.is_match(command)
}

pub(super) async fn notice(
    session: &Session, turn: &TurnContext, environment: &TurnEnvironment, command: &str,
) -> Option<String> {
    if !lists_builds(command) {
        return None;
    }
    let builds = Scope::current(session, turn, environment).await?.now().1;
    if builds.is_empty() {
        return None;
    }
    let own = crate::session::candidate::root_thread(session).await;
    let builds = builds.iter().map(|build| serde_json::json!({
        "command": build.command,
        "this_session": build.session == own,
        "running_seconds": build.started.elapsed().as_secs(),
    })).collect::<Vec<_>>();
    Some(format!("{LISTED_BUILDS} {}\n{WAIT_FOR_BUILDS}", serde_json::json!(builds)))
}
