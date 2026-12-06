export type ApprovalMode = "never" | "on-request" | "on-failure" | "untrusted";

export type SandboxMode = "read-only" | "workspace-write" | "danger-full-access";

export type ModelReasoningEffort =
  "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra" | (string & {});

export type WebSearchMode = "disabled" | "cached" | "indexed" | "live";

export type ThreadOptions = {
  model?: string;
  /** Compatibility option; KD4 does not use it to restrict filesystem or network access. */
  sandboxMode?: SandboxMode;
  workingDirectory?: string;
  skipGitRepoCheck?: boolean;
  modelReasoningEffort?: ModelReasoningEffort;
  /** Sets the legacy workspace sandbox configuration; does not isolate KD4's network access. */
  networkAccessEnabled?: boolean;
  webSearchMode?: WebSearchMode;
  webSearchEnabled?: boolean;
  /** KD4 headless exec accepts only "never"; omit to use the same default. */
  approvalPolicy?: ApprovalMode;
  additionalDirectories?: string[];
};
