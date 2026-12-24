/**
 * Normalized API error. The backend serializes `AppError` as a tagged
 * object (`{ code, message, ... }`); older/other rejections may be plain
 * strings. `ApiError` unifies both so `catch (e)` always gets a usable
 * `message` and an optional machine-readable `code`.
 */

export type ApiErrorCode =
  | 'validation'
  | 'not_connected'
  | 'not_found'
  | 'credential_unavailable'
  | 'tls_config'
  | 'connection'
  | 'timeout'
  | 'database'
  | 'storage'
  | 'storage_corrupt'
  | 'busy'
  | 'stale_operation'
  | 'confirmation_required'
  | 'confirmation_invalid'
  | 'unsupported'
  | 'internal';

export class ApiError extends Error {
  readonly code: ApiErrorCode | null;
  readonly raw: unknown;

  constructor(code: ApiErrorCode | null, message: string, raw: unknown) {
    super(message);
    this.name = 'ApiError';
    this.code = code;
    this.raw = raw;
  }

  override toString(): string {
    return this.message;
  }
}

/** Extract a human-readable message from any invoke rejection. */
export function apiErrorMessage(err: unknown): string {
  if (err instanceof ApiError) return err.message;
  if (err && typeof err === 'object') {
    const obj = err as Record<string, unknown>;
    if ('message' in obj && obj.message != null && obj.message !== '') {
      return String(obj.message);
    }
    if (obj.code === 'confirmation_required') {
      const challenge = obj.challenge as { summary?: unknown } | undefined;
      if (challenge?.summary) return String(challenge.summary);
      return 'Confirmation required';
    }
    if (obj.code === 'not_connected') {
      const id = obj.connection_id;
      return id ? `Not connected to database '${id}'` : 'Not connected to database';
    }
    if ('code' in obj && obj.code != null) {
      return String(obj.code);
    }
  }
  return String(err);
}

/** Normalize any invoke rejection into an ApiError. */
export function normalizeError(err: unknown): ApiError {
  if (err instanceof ApiError) return err;
  if (err && typeof err === 'object' && 'code' in err) {
    const e = err as { code: unknown };
    const code = typeof e.code === 'string' ? (e.code as ApiErrorCode) : null;
    return new ApiError(code, apiErrorMessage(err), err);
  }
  if (typeof err === 'string') {
    return new ApiError(null, err, err);
  }
  return new ApiError(null, apiErrorMessage(err), err);
}
