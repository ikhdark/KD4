export type ApprovalMode = "never" | "on-request" | "on-failure" | "untrusted";

export type ModelReasoningEffort =
  "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | (string & {});

export type ThreadOptions = {
  model?: string;
  /** Named permission profile to resolve using the Codex configuration. */
  permissions?: string;
  workingDirectory?: string;
  skipGitRepoCheck?: boolean;
  modelReasoningEffort?: ModelReasoningEffort;
  /** KD4 headless exec accepts only "never"; omit to use the same default. */
  approvalPolicy?: ApprovalMode;
  additionalDirectories?: string[];
};
