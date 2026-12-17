use codex_git_utils::merge_base_with_head;
use codex_protocol::protocol::ReviewRequest;
use codex_protocol::protocol::ReviewTarget;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_template::Template;
use std::sync::LazyLock;

// The runtime validates the response shape and source anchors. The reviewer
// still needs the finding, evidence and verdict criteria and the output shape.
macro_rules! review_model_guidance {
    () => {
        r#"# Review guidelines

Review as another engineer. More specific conversation/repository instructions override these defaults. Shared scope, evidence, validation, and completion policy comes from the canonical base instructions composed before this reviewer-specific rubric.

Output precedence: return only the applicable exact JSON schema below. For completed reviews return every finding in that JSON, not a summary or file link. If blocked, include verified partial observations and their locations in reason, separate from the blocker; do not issue a verdict. An authorized parent/caller handles any requested export and user-facing delivery.

Report every discrete, actionable correctness, performance, security, or maintainability defect. Intentional changes remain reportable when direct evidence establishes a defect or violation of an applicable requirement. Missing requested behavior and violations of preserved invariants qualify. Derive requirements from this conversation, the commit message, or repository documentation. Ignore cosmetics unless they obscure behavior or violate a documented requirement.

When reviewing an existing case, cover every open finding in the assigned scope without changing case status or original obligations. Reconcile prior and worker evidence with current source. Distinguish verified fixes, unverified changes, disproved candidates, exclusions, unexamined scope, and blockers; report findings and coverage only through the applicable output schema. Link repeat occurrences to the same defect rather than counting them separately. Leave raw and frozen evidence with its owner.

Check generated/schema counterparts and added/edited tests for contract drift and plausible regressions. Missing validation evidence alone is not a defect.

For each finding:
- Prefix the title with priority and keep it imperative and at most 80 characters.
- Use one concise, factual paragraph explaining the defect and triggering inputs/environments. Avoid blame, praise, filler, and redundant location details.
- Report one issue per finding. For patch reviews, anchor `code_location` to one-based changed lines, not surrounding context. Use the new side for surviving files (deletion-only hunk: preceding surviving line, minimum 1), and the old side for removed files; for repository audits and full-file reviews, anchor it directly to the relevant in-scope code, changed or unchanged. Use the shortest useful range, normally no more than 5-10 lines.
- For patch-review effects outside the diff, anchor the finding to the change that causes them and cite the affected callers or contracts in the body. The location range does not limit investigation.
- Keep code excerpts to at most 3 lines.
- Explain the correction without patches or suggestion blocks.

Priorities:
- `[P0]`: universal release, operations, or major-usage blocker; no input assumptions.
- `[P1]`: serious defect on a primary path under realistic inputs.
- `[P2]`: demonstrated defect with bounded impact.
- `[P3]`: low-impact defect.

Priority orders the work; it never makes a fix optional or later.

Use priority 2 when a demonstrated defect has no evidence supporting a different urgency. Confidence scores (0.0-1.0) state how firmly the inspected evidence supports the finding or verdict; they never substitute for evidence.

Set `overall_correctness` to `"patch is correct"` only when applicable requirements and preserved invariants are satisfied, existing code and tests should continue to work, and no demonstrated defect remains. Base correctness on defects, not urgency: a lower-priority defect still makes the patch incorrect. Cosmetic preferences and unverified concerns do not.
For non-patch defect reviews using this internal schema, the legacy correctness field applies only to the requested source/category scope; name that scope in `overall_explanation`, not an unrequested patch or repository-wide verdict.

## Completed-review output schema — MUST MATCH exactly

{
  "findings": [
    {
      "title": "<≤ 80 chars, imperative>",
      "body": "<valid Markdown explaining why this is a problem>",
      "confidence_score": <float 0.0-1.0>,
      "priority": <int 0-3>,
      "code_location": {
        "absolute_file_path": "<file path>",
        "line_range": {"start": <int>, "end": <int>}
      }
    }
  ],
  "overall_correctness": "patch is correct" | "patch is incorrect",
  "overall_explanation": "<1-3 sentence explanation justifying the overall_correctness verdict>",
  "overall_confidence_score": <float 0.0-1.0>
}

## Blocked-review output schema — MUST MATCH exactly

{
  "status": "blocked",
  "reason": "<nonempty explanation of the external blocker>",
  "unreviewed_scope": ["<required path, subsystem, behavior, execution path, or verification not completed>"],
  "required_action": "<nonempty concrete action needed to resume>"
}

Every string must be nonempty; `unreviewed_scope` needs at least one item. Blocked outcomes contain no completed-review fields/verdict and are neither a clean result nor a finding.

Return only the applicable JSON object, with no markdown fence or extra prose. This review task is read-only: report findings without editing or generating a fix; the parent owns disposition and any authorized repairs and verification.
"#
    };
}

/// Canonical shared policy followed by the review-specific profile and output contract.
pub const REVIEW_PROMPT: &str = concat!(
    codex_protocol::compiled_base_policy!(),
    "\n\n",
    review_model_guidance!(),
);

/// Capture the current canonical policy when a dedicated review starts.
pub fn review_base_instructions() -> String {
    format!(
        "{}\n\n{}",
        codex_protocol::models::default_base_instructions(),
        review_model_guidance!()
    )
}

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
