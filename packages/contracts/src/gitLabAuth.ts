import { Schema } from "effect";

export const GitLabAuthPendingFlow = Schema.Struct({
  verificationUrl: Schema.NullOr(Schema.String),
  userCode: Schema.NullOr(Schema.String),
  rawOutput: Schema.String,
  startedAt: Schema.String,
});
export type GitLabAuthPendingFlow = typeof GitLabAuthPendingFlow.Type;

export const GitLabAuthStatus = Schema.Struct({
  /** Whether `gitlab-login` is installed on the host. */
  available: Schema.Boolean,
  /** Whether this client scope currently holds an active in-memory GitLab session. */
  authenticated: Schema.Boolean,
  /** True when a previously active session expired and needs re-authentication. */
  expired: Schema.Boolean,
  /** ISO timestamp when the current session expires, if known. */
  expiresAt: Schema.NullOr(Schema.String),
  /** Normalized GitLab instance URL for the active or pending session, if known. */
  gitlabUrl: Schema.optionalKey(Schema.NullOr(Schema.String)),
  /** Human-readable status text (e.g. from `gitlab-login status` or login confirmation). */
  statusText: Schema.NullOr(Schema.String),
  /** Active interactive device-authorization flow waiting for user approval. */
  pendingFlow: Schema.NullOr(GitLabAuthPendingFlow),
  /** Last error message from a failed login/logout attempt, if any. */
  lastError: Schema.NullOr(Schema.String),
});
export type GitLabAuthStatus = typeof GitLabAuthStatus.Type;

export const GitLabAuthStartLoginInput = Schema.Struct({
  /** Optional self-hosted GitLab URL (e.g. https://gitlab.company.com). */
  gitlabUrl: Schema.optionalKey(Schema.NullOr(Schema.String)),
});
export type GitLabAuthStartLoginInput = typeof GitLabAuthStartLoginInput.Type;

export const GitLabAuthEmptyInput = Schema.Struct({});
export type GitLabAuthEmptyInput = typeof GitLabAuthEmptyInput.Type;

export const GitLabAuthEvent = Schema.Struct({
  status: GitLabAuthStatus,
});
export type GitLabAuthEvent = typeof GitLabAuthEvent.Type;
