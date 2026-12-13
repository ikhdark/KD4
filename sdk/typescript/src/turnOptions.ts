export type TurnOptions = {
  /** JSON schema describing the expected agent output. Treat it as immutable during the turn. */
  outputSchema?: unknown;
  /** Allow an exactly empty answer for this request only. Ignored under an output schema; later accepted input revokes it. Required work and completion hooks still apply. */
  allowNoProse?: boolean;
  /** AbortSignal to cancel the turn. */
  signal?: AbortSignal;
};
