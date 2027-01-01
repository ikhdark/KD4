export type TurnOptions = {
  /** JSON schema describing the expected agent output. Treat it as immutable during the turn. */
  outputSchema?: unknown;
  /** AbortSignal to cancel the turn. */
  signal?: AbortSignal;
};
