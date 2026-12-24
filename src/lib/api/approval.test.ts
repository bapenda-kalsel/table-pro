import { describe, expect, it, vi } from 'vitest';
import { normalizeError } from './errors';
import { ApprovalCancelledError, challengeOf, isApprovalCancelled, withProdGuard } from './approval';
import { confirmDialog } from '$lib/stores/confirm.svelte';

describe('production approval guard', () => {
  it('extracts challenge from normalized backend ConfirmationRequired error', () => {
    const err = normalizeError({
      code: 'confirmation_required',
      challenge: {
        token: 'abc-1',
        summary: 'Restore SQL dump?',
        connection_name: 'Production',
      },
    });
    expect(challengeOf(err)).toEqual({
      token: 'abc-1',
      summary: 'Restore SQL dump?',
      connection_name: 'Production',
    });
  });

  it('replays call with one-shot token when approved', async () => {
    const askSpy = vi.spyOn(confirmDialog, 'ask').mockResolvedValueOnce(true);
    const fn = vi.fn(async (tok?: string) => {
      if (!tok) {
        throw normalizeError({
          code: 'confirmation_required',
          challenge: { token: 'tok-ok', summary: 'Run write', connection_name: 'Prod' },
        });
      }
      return `done:${tok}`;
    });

    await expect(withProdGuard(fn)).resolves.toBe('done:tok-ok');
    expect(fn).toHaveBeenCalledTimes(2);
    expect(fn).toHaveBeenNthCalledWith(1);
    expect(fn).toHaveBeenNthCalledWith(2, 'tok-ok');
    askSpy.mockRestore();
  });

  it('throws ApprovalCancelledError when user declines', async () => {
    const askSpy = vi.spyOn(confirmDialog, 'ask').mockResolvedValueOnce(false);
    const fn = vi.fn(async () => {
      throw normalizeError({
        code: 'confirmation_required',
        challenge: { token: 'tok-no', summary: 'Run write', connection_name: 'Prod' },
      });
    });

    let caught: unknown;
    try {
      await withProdGuard(fn);
    } catch (e) {
      caught = e;
    }
    expect(caught).toBeInstanceOf(ApprovalCancelledError);
    expect(isApprovalCancelled(caught)).toBe(true);
    expect(fn).toHaveBeenCalledTimes(1);
    askSpy.mockRestore();
  });
});
