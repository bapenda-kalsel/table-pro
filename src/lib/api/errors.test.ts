import { describe, expect, it } from 'vitest';
import { ApiError, apiErrorMessage, normalizeError } from './errors';

describe('normalizeError', () => {
  it('maps tagged backend errors to ApiError with code', () => {
    const raw = { code: 'tls_config', message: 'TLS mode is required' };
    const err = normalizeError(raw);
    expect(err).toBeInstanceOf(ApiError);
    expect(err.code).toBe('tls_config');
    expect(err.message).toBe('TLS mode is required');
    expect(String(err)).toBe('TLS mode is required');
  });

  it('maps plain string rejections to ApiError without code', () => {
    const err = normalizeError('not connected to database');
    expect(err.code).toBeNull();
    expect(err.message).toBe('not connected to database');
  });

  it('keeps ApiError instances as-is', () => {
    const err = new ApiError('database', 'x', null);
    expect(normalizeError(err)).toBe(err);
  });

  it('extracts message from generic objects instead of [object Object]', () => {
    expect(apiErrorMessage({ message: 'boom' })).toBe('boom');
    expect(apiErrorMessage({})).toBe('[object Object]');
    expect(apiErrorMessage(null)).toBe('null');
  });

  it('maps confirmation_required without message field to ApiError preserving code and summary', () => {
    const raw = {
      code: 'confirmation_required',
      challenge: {
        token: 'tok-123',
        summary: 'Drop table users?',
        connection_name: 'Prod DB',
      },
    };
    const err = normalizeError(raw);
    expect(err).toBeInstanceOf(ApiError);
    expect(err.code).toBe('confirmation_required');
    expect(err.message).toBe('Drop table users?');
    expect(err.raw).toBe(raw);
  });

  it('maps not_connected without message field to readable ApiError', () => {
    const raw = { code: 'not_connected', connection_id: 'prod-1' };
    const err = normalizeError(raw);
    expect(err.code).toBe('not_connected');
    expect(err.message).toBe("Not connected to database 'prod-1'");
  });

  it('wraps unknown values with a readable message', () => {
    expect(normalizeError(42).message).toBe('42');
  });
});
