//! Resolve the review target and source scope before rendering the request.
//! Reviewer instructions and the parent-facing exit text have separate lifecycles.

pub(super) mod exit;
pub(super) mod instructions;

use codex_git_utils::merge_base_with_head;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::ReviewTarget;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_template::Template;
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedReviewRequest {
    pub target: ReviewTarget,
    pub prompt: String,
    pub user_facing_hint: String,
    pub source_scope: codex_git_utils::ReviewSourceScope,
}

const UNCOMMITTED_PROMPT: &str = "Review the current code changes (staged, unstaged, and untracked files) and provide prioritized findings. Run `git --no-optional-locks -c core.fsmonitor=false -c status.relativePaths=false status --short --untracked-files=all`, `git --no-replace-objects --no-optional-locks -c core.fsmonitor=false diff --no-ext-diff --no-textconv --no-renames --ignore-submodules=dirty --submodule=short --no-relative --`, and `git --no-replace-objects --no-optional-locks -c core.fsmonitor=false diff --no-ext-diff --no-textconv --no-renames --submodule=short --no-relative --cached --` to establish the scope. Read relevant untracked files directly; git diff does not include their contents. Anchor findings to the net change from HEAD to the worktree (index to worktree if unborn), staged changes or eligible untracked source. Check the net hunk when staged and unstaged edits overlap.";

const BASE_BRANCH_PROMPT: &str = "Review the code changes against the base branch '{{base_branch}}'. The merge base commit for this comparison is {{merge_base_sha}}. Run `git --no-replace-objects --no-optional-locks -c core.fsmonitor=false diff --no-ext-diff --no-textconv --no-relative {{merge_base_sha}} --` to inspect tracked changes relative to {{base_branch}}, including staged and unstaged edits. Provide prioritized, actionable findings.";
static BASE_BRANCH_PROMPT_TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(BASE_BRANCH_PROMPT)
        .unwrap_or_else(|err| panic!("base branch review prompt must parse: {err}"))
});

const COMMIT_PROMPT_WITH_TITLE: &str = "Review the code changes introduced by commit {{sha}} (\"{{title}}\"). Run `{{diff_command}}` to inspect the host-selected immutable comparison: merge commits compare with their first parent, and root commits compare with the empty tree. Do not substitute current workspace contents for immutable commit source. Provide prioritized, actionable findings.";
const COMMIT_PROMPT: &str = "Review the code changes introduced by commit {{sha}}. Run `{{diff_command}}` to inspect the host-selected immutable comparison: merge commits compare with their first parent, and root commits compare with the empty tree. Do not substitute current workspace contents for immutable commit source. Provide prioritized, actionable findings.";
static COMMIT_PROMPT_WITH_TITLE_TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(COMMIT_PROMPT_WITH_TITLE)
        .unwrap_or_else(|err| panic!("commit review prompt with title must parse: {err}"))
});
static COMMIT_PROMPT_TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    Template::parse(COMMIT_PROMPT)
        .unwrap_or_else(|err| panic!("commit review prompt must parse: {err}"))
});

pub fn resolve_review_request(
    request: ReviewRequest,
    cwd: &AbsolutePathBuf,
) -> anyhow::Result<ResolvedReviewRequest> {
    let mut target = request.target;
    let source_scope =
        codex_git_utils::ReviewSourceScope::capture(cwd, &target).map_err(anyhow::Error::msg)?;
    if let ReviewTarget::Commit { sha, .. } = &mut target {
        *sha = source_scope
            .comparison_revision()
            .ok_or_else(|| anyhow::anyhow!("missing captured review commit"))?
            .to_owned();
    }
    let prompt = review_prompt_for_scope(&target, cwd, &source_scope)?;
    let user_facing_hint = request
        .user_facing_hint
        .unwrap_or_else(|| user_facing_hint(&target));

    Ok(ResolvedReviewRequest {
        target,
        prompt,
        user_facing_hint,
        source_scope,
    })
}

fn review_prompt_for_scope(
    target: &ReviewTarget,
    cwd: &AbsolutePathBuf,
    source_scope: &codex_git_utils::ReviewSourceScope,
) -> anyhow::Result<String> {
    if let ReviewTarget::BaseBranch { branch } = target {
        let revision = source_scope.comparison_revision()
            .ok_or_else(|| anyhow::anyhow!("missing captured review comparison"))?;
        return Ok(render_review_prompt(&BASE_BRANCH_PROMPT_TEMPLATE,
            [("base_branch", branch.as_str()), ("merge_base_sha", revision)]));
    }
    if let ReviewTarget::Commit { title, .. } = target {
        let revision = source_scope
            .comparison_revision()
            .ok_or_else(|| anyhow::anyhow!("missing captured review commit"))?;
        let diff_command = source_scope
            .commit_diff_command()
            .map_err(anyhow::Error::msg)?;
        return Ok(if let Some(title) = title {
            render_review_prompt(
                &COMMIT_PROMPT_WITH_TITLE_TEMPLATE,
                [
                    ("sha", revision),
                    ("title", title.as_str()),
                    ("diff_command", diff_command.as_str()),
                ],
            )
        } else {
            render_review_prompt(
                &COMMIT_PROMPT_TEMPLATE,
                [("sha", revision), ("diff_command", diff_command.as_str())],
            )
        });
    }
    review_prompt(target, cwd)
}

pub fn review_prompt(target: &ReviewTarget, cwd: &AbsolutePathBuf) -> anyhow::Result<String> {
    match target {
        ReviewTarget::UncommittedChanges => Ok(UNCOMMITTED_PROMPT.to_string()),
        ReviewTarget::BaseBranch { branch } => {
            let commit = merge_base_with_head(cwd, branch)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot review base branch '{branch}': repository HEAD or base branch could not be resolved"
                )
            })?;
            Ok(render_review_prompt(
                &BASE_BRANCH_PROMPT_TEMPLATE,
                [
                    ("base_branch", branch.as_str()),
                    ("merge_base_sha", commit.as_str()),
                ],
            ))
        }
        ReviewTarget::Commit { .. } => {
            let source_scope = codex_git_utils::ReviewSourceScope::capture(cwd, target)
                .map_err(anyhow::Error::msg)?;
            review_prompt_for_scope(target, cwd, &source_scope)
        }
        ReviewTarget::Custom { instructions } => {
            let prompt = instructions.trim();
            if prompt.is_empty() {
                anyhow::bail!("Review prompt cannot be empty");
            }
            Ok(prompt.to_string())
        }
    }
}

fn render_review_prompt<'a, const N: usize>(
    template: &Template,
    variables: [(&'a str, &'a str); N],
) -> String {
    template
        .render(variables)
        .unwrap_or_else(|err| panic!("review prompt template must render: {err}"))
}

pub fn user_facing_hint(target: &ReviewTarget) -> String {
    match target {
        ReviewTarget::UncommittedChanges => "current changes".to_string(),
        ReviewTarget::BaseBranch { branch } => format!("changes against '{branch}'"),
        ReviewTarget::Commit { sha, title } => {
            let short_sha: String = sha.chars().take(7).collect();
            if let Some(title) = title {
                format!("commit {short_sha}: {title}")
            } else {
                format!("commit {short_sha}")
            }
        }
        ReviewTarget::Custom { instructions } => instructions.trim().to_string(),
    }
}

impl From<ResolvedReviewRequest> for ReviewRequest {
    fn from(resolved: ResolvedReviewRequest) -> Self {
        ReviewRequest {
            target: resolved.target,
            user_facing_hint: Some(resolved.user_facing_hint),
        }
    }
}
