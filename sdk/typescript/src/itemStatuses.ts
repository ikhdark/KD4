const base = ["completed", "failed"] as const;
export const inProgress = "in_progress";
export const wireInProgress = "inProgress";
export const yielded = "yielded";

export const toolStatuses = [inProgress, ...base] as const;
export const declinableStatuses = [...toolStatuses, "declined"] as const;
const terminal = [...base, "cancelled", "unknown"] as const;
export const dynamicToolStatuses = [inProgress, ...terminal] as const;
export const wireToolStatuses = [wireInProgress, ...terminal] as const;
export const cellStatuses = [inProgress, yielded, ...terminal, "terminated"] as const;
export const agentStatuses = [
  "pending_init",
  "running",
  "interrupted",
  "completed",
  "errored",
  "shutdown",
  "not_found",
] as const;
export const messagePhases = ["commentary", "partial_answer", "final_answer"] as const;
export const agentStopCause = "subagent_context_budget";
export const collabTools = ["spawn_agent", "send_input", "resume_agent", "wait", "close_agent"] as const;
export const patchChangeKinds = ["add", "delete", "update"] as const;
export const commandStreams = ["stdout", "stderr"] as const;
export const finalMessageOrigins = ["assistant_final", "legacy_unphased", "plan"] as const;
export const turnFailureDispositions = ["failed", "interrupted", "transport_lost"] as const;
