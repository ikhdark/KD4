export type TurnOptions = {
  /** JSON schema describing the expected agent output. Treat it as immutable during the turn. */
  outputSchema?: unknown;
  /** Explicitly allow an exactly empty final answer for this request only. */
  allowNoProse?: boolean;
  /** AbortSignal to cancel the turn. */
  signal?: AbortSignal;
};
