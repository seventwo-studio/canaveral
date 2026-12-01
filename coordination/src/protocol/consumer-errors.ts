export type ErrorOutcome = "unknown" | undefined;
/** Base for all SDK errors. `outcome === "unknown"` means a mutation may or may not have taken effect. */
export class ConsumerError extends Error {
  readonly code: string;
  readonly outcome: ErrorOutcome;
  readonly requestId: string | undefined;
  /** SDK errors never authorize an automatic retry; service errors echo the controller's hint. */
  readonly retryable: boolean;
  constructor(name: string, message: string, code: string, options: { outcome?: "unknown"; requestId?: string; retryable?: boolean } = {}) {
    super(message);
    this.name = name; this.code = code; this.outcome = options.outcome;
    this.requestId = options.requestId; this.retryable = options.retryable ?? false;
  }
}
/** Invalid local options or request, raised before any network activity. */
export class ConsumerConfigurationError extends ConsumerError {
  constructor(message: string, code = "invalid_configuration") { super("ConsumerConfigurationError", message, code); }
}
